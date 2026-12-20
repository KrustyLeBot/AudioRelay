//! The AudioRelay service: network thread, real-time audio thread and the
//! control loop (hotplug, discovery, status).
//!
//! ```text
//!  UDP ──► net thread ──(lock-free queue)──► audio thread ──► ALSA hw: (Game, Chat)
//!            │ handshake, pings                  │ mixing, jitter buffers
//!            ▼                                   ▼
//!         clients table                  mic capture ──► UDP to every PC
//! ```
//!
//! The audio thread runs with SCHED_FIFO and never allocates, locks or does
//! file I/O once started: commands reach it through an mpsc channel it polls
//! with `try_recv`, audio through the SPSC queue.

use crate::alsa::{self, Direction, Pcm, XferError};
use crate::cards::{self, Headset};
use crate::sysinfo;
use audiorelay_core::auth::{self, Key};
use audiorelay_core::jitter::{JitterBuffer, JitterConfig, PacketMeta};
use audiorelay_core::mix::Limiter;
use audiorelay_core::proto::{self, Kind, RejectReason};
use audiorelay_core::spsc;
use audiorelay_core::stats::{Avg, LatencyWindow};
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU16, AtomicU32, AtomicU8, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

pub const MAX_CLIENTS: usize = 4;
pub const STATUS_PATH: &str = "/run/audiorelay/status";

/// Monotonic clock in µs (CLOCK_MONOTONIC through std).
pub fn now_us() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_micros() as u64
}

#[derive(Debug, Clone)]
pub struct Settings {
    pub key: Option<Key>,
    pub port: u16,
    pub name: String,
    /// Upstream packet duration (1000–5000 µs).
    pub packet_us: u32,
    pub alsa_period_us: u32,
    pub alsa_periods: u32,
    pub jitter_min_us: u32,
    pub profiles: String,
    pub realtime: bool,
    /// Test mode: no sound card, a timer plays the role of the Game output.
    pub null_audio: bool,
}

impl Settings {
    pub fn frames_per_packet(&self) -> usize {
        (self.packet_us.clamp(1000, 5000) as u64 * proto::SAMPLE_RATE as u64 / 1_000_000) as usize
    }
}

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

#[derive(Default)]
pub struct Shared {
    pub clients: [ClientShared; MAX_CLIENTS],
    pub device_present: AtomicBool,
    pub device_lost: AtomicBool,
    pub cpu_permille: AtomicU16,
    pub link: AtomicU8,
    pub wifi_dbm: AtomicI64,
    pub wifi_quality: AtomicU8,
    pub stop: AtomicBool,
    /// Latest human-readable status, written by the audio thread with
    /// `try_lock` (never blocks it).
    pub status: Mutex<StatusText>,
}

#[derive(Default, Clone)]
pub struct StatusText {
    pub headset: String,
    pub route: String,
    pub alsa: String,
    pub underruns: u32,
    pub clients: Vec<String>,
}

pub enum AudioCmd {
    Device(Box<Device>),
    ClientUp { slot: usize, addr: SocketAddr, session: u32, name: String },
    ClientDown { slot: usize },
}

pub struct Device {
    pub headset: Headset,
    pub game: Pcm,
    pub chat: Option<Pcm>,
    pub mic: Option<Pcm>,
}

pub fn open_device(h: &Headset, s: &Settings) -> std::io::Result<Device> {
    let period = (s.alsa_period_us as u64 * proto::SAMPLE_RATE as u64 / 1_000_000).max(16) as u32;
    let game = Pcm::open(h.card, h.game.device, Direction::Playback, h.game.channels, proto::SAMPLE_RATE, period, s.alsa_periods, false)?;
    let chat = match &h.chat {
        Some(c) => match Pcm::open(h.card, c.device, Direction::Playback, c.channels, proto::SAMPLE_RATE, period, s.alsa_periods, false) {
            Ok(p) => Some(p),
            Err(e) => {
                log(&format!("Chat output hw:{},{} unavailable ({e}), mixing Chat into Game", h.card, c.device));
                None
            }
        },
        None => None,
    };
    let mic = match &h.mic {
        Some(m) => {
            let mp = (s.alsa_period_us as u64 * m.rate as u64 / 1_000_000).max(16) as u32;
            match Pcm::open(h.card, m.device, Direction::Capture, m.channels, m.rate, mp, 4, false) {
                Ok(p) => Some(p),
                Err(e) => {
                    log(&format!("Microphone hw:{},{} unavailable ({e})", h.card, m.device));
                    None
                }
            }
        }
        None => None,
    };
    let mut headset = h.clone();
    if chat.is_none() {
        headset.chat = None;
    }
    if mic.is_none() {
        headset.mic = None;
    }
    Ok(Device { headset, game, chat, mic })
}

pub fn log(msg: &str) {
    eprintln!("{msg}");
}

fn random_bytes<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    use std::io::Read;
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        let _ = f.read_exact(&mut b);
    } else {
        // Fallback: time-based (only used if /dev/urandom is missing).
        let t = now_us().to_le_bytes();
        for (i, x) in b.iter_mut().enumerate() {
            *x = t[i % 8] ^ (i as u8).wrapping_mul(151);
        }
    }
    b
}

pub fn set_realtime(priority: i32) -> bool {
    unsafe {
        // Only `sched_priority` is read by the kernel; the other (musl
        // specific) fields stay zero.
        let mut param: libc::sched_param = std::mem::zeroed();
        param.sched_priority = priority;
        libc::pthread_setschedparam(libc::pthread_self(), libc::SCHED_FIFO, &param) == 0
    }
}

pub fn set_dscp(sock: &UdpSocket) {
    use std::os::fd::AsRawFd;
    let tos: libc::c_int = proto::DSCP_EF_TOS as libc::c_int;
    unsafe {
        libc::setsockopt(
            sock.as_raw_fd(),
            libc::IPPROTO_IP,
            libc::IP_TOS,
            &tos as *const _ as *const libc::c_void,
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        );
        // Also raise the socket priority so the Wi-Fi driver queues it as voice.
        let prio: libc::c_int = 6;
        libc::setsockopt(
            sock.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PRIORITY,
            &prio as *const _ as *const libc::c_void,
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        );
    }
}

// ---------------------------------------------------------------------------
// Network thread.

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

pub fn net_thread(
    sock: UdpSocket,
    settings: Settings,
    shared: Arc<Shared>,
    mut queue: spsc::Producer,
    cmd: mpsc::Sender<AudioCmd>,
) {
    if settings.realtime && !set_realtime(70) {
        log("Note: could not set real-time priority for the network thread");
    }
    sock.set_read_timeout(Some(Duration::from_millis(100))).ok();
    let mut pending: Vec<Pending> = Vec::new();
    let mut clients: [Option<ClientEntry>; MAX_CLIENTS] = Default::default();
    let mut out = [0u8; proto::MAX_PACKET];
    let mut buf = [0u8; spsc::SLOT_BYTES];
    let mut last_housekeeping = 0u64;
    let mut last_unknown_reply = 0u64;
    let fpp = settings.frames_per_packet() as u16;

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
                        let _ = cmd.send(AudioCmd::ClientDown { slot: i });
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
                let _ = cmd.send(AudioCmd::ClientUp { slot: si, addr: from, session, name: p.name.clone() });
                let w = proto::Welcome {
                    mac: auth::server_mac(&key, &p.nonce_s, &p.nonce_c, session),
                    frames_per_packet: fpp,
                    mic_rate: proto::SAMPLE_RATE,
                    server_build: audiorelay_core::BUILD,
                };
                let n = proto::write_welcome(&mut out, session, &w);
                let _ = sock.send_to(&out[..n], from);
                log(&format!("PC connected: {} ({from})", p.name));
            }
            Some(Kind::Bye) => {
                if let Some(i) = find(&clients) {
                    log(&format!("PC disconnected: {from}"));
                    clients[i] = None;
                    shared.clients[i].active.store(false, Ordering::Release);
                    let _ = cmd.send(AudioCmd::ClientDown { slot: i });
                }
            }
            _ => {}
        }
    }
}

// ---------------------------------------------------------------------------
// Audio thread.

struct Source {
    active: bool,
    addr: Option<SocketAddr>,
    session: u32,
    name: String,
    jb: JitterBuffer,
    latency: LatencyWindow,
    one_way: LatencyWindow,
    packetize: Avg,
    network: Avg,
    jbuf: Avg,
    alsa: Avg,
    mic_overruns_seen: u32,
    last_stats: proto::Stats,
}

pub struct AudioParams {
    pub fpp: usize,
    pub period_hint: usize,
    pub jitter_min_us: u32,
    pub realtime: bool,
    pub null_audio: bool,
}

pub fn audio_thread(
    sock: UdpSocket,
    params: AudioParams,
    shared: Arc<Shared>,
    mut queue: spsc::Consumer,
    cmds: mpsc::Receiver<AudioCmd>,
) {
    if params.realtime {
        if set_realtime(80) {
            log("Audio thread running with real-time priority (SCHED_FIFO 80)");
        } else {
            log("Warning: real-time priority refused; audio may crackle under load");
        }
    }
    let rate = proto::SAMPLE_RATE;
    let fpp = params.fpp;
    let mut sources: Vec<Source> = (0..MAX_CLIENTS)
        .map(|_| Source {
            active: false,
            addr: None,
            session: 0,
            name: String::with_capacity(64),
            jb: JitterBuffer::new(JitterConfig::new(proto::UPSTREAM_CHANNELS, fpp, rate, params.jitter_min_us)),
            latency: LatencyWindow::new(),
            one_way: LatencyWindow::new(),
            packetize: Avg::default(),
            network: Avg::default(),
            jbuf: Avg::default(),
            alsa: Avg::default(),
            mic_overruns_seen: 0,
            last_stats: proto::Stats::default(),
        })
        .collect();

    // All buffers sized for the largest period we may get (8192 frames).
    const MAXF: usize = 8192;
    let mut src_buf = vec![0i16; MAXF * proto::UPSTREAM_CHANNELS];
    let mut game_acc = vec![0i32; MAXF * 2];
    let mut chat_acc = vec![0i32; MAXF * 2];
    let mut game_mix = vec![0i16; MAXF * 2];
    let mut chat_mix = vec![0i16; MAXF * 2];
    let mut dev_out = vec![0i16; MAXF * 2];
    let mut mic_raw = vec![0i16; MAXF * 2];
    let mut mic_pkt = vec![0i16; 4096];
    let mut out = [0u8; proto::MAX_PACKET];
    let mut game_lim = Limiter::new(rate);
    let mut chat_lim = Limiter::new(rate);

    let mut dev: Option<Box<Device>> = None;
    let mut underruns: u32 = 0;
    let mut mic_overruns: u32 = 0;
    let mut mic_fill = 0usize;
    let mut mic_seq: u32 = 0;
    let mut mic_frames_per_packet = fpp;
    let mut mic_rate = rate;
    let mut last_report = now_us();
    let mut stats_buf = proto::Stats::default();
    let mut status_clients: Vec<String> = Vec::with_capacity(MAX_CLIENTS);
    let mut next_tick = now_us();

    while !shared.stop.load(Ordering::Relaxed) {
        // 1. Commands.
        while let Ok(c) = cmds.try_recv() {
            match c {
                AudioCmd::Device(d) => {
                    log(&format!(
                        "Headset ready: {} [{}], period {} frames, buffer {} frames",
                        d.headset.name,
                        d.headset.route_label(),
                        d.game.period,
                        d.game.buffer
                    ));
                    if let Some(m) = &d.mic {
                        mic_rate = m.rate;
                        mic_frames_per_packet = (m.rate as usize * fpp / rate as usize).clamp(8, 1024);
                    }
                    mic_fill = 0;
                    // Pre-fill one period of silence so the stream starts.
                    let n = d.game.period as usize * d.game.channels as usize;
                    dev_out[..n].iter_mut().for_each(|s| *s = 0);
                    let _ = d.game.write(&dev_out[..n]);
                    if let Some(c) = &d.chat {
                        let n = c.period as usize * c.channels as usize;
                        let _ = c.write(&dev_out[..n]);
                    }
                    shared.device_present.store(true, Ordering::Release);
                    dev = Some(d);
                }
                AudioCmd::ClientUp { slot, addr, session, name } => {
                    let s = &mut sources[slot];
                    s.active = true;
                    s.addr = Some(addr);
                    s.session = session;
                    s.name = name;
                    s.jb.reset();
                    s.jb.counters = Default::default();
                    s.mic_overruns_seen = mic_overruns;
                }
                AudioCmd::ClientDown { slot } => {
                    let s = &mut sources[slot];
                    s.active = false;
                    s.addr = None;
                    s.jb.reset();
                }
            }
        }

        // 2. Wait for the clock: the Game output, or a timer without headset.
        let period = match &dev {
            Some(d) => {
                if !wait_writable(&d.game, 100) {
                    // Timed out: device stalled or unplugged.
                    if d.game.delay().is_none() {
                        drop_device(&mut dev, &shared, "Game output stopped responding");
                        continue;
                    }
                }
                d.game.period as usize
            }
            None => {
                // No headset: keep a steady pace on the system clock.
                let step = params.period_hint as u64 * 1_000_000 / rate as u64;
                next_tick += step;
                let now = now_us();
                if next_tick > now {
                    std::thread::sleep(Duration::from_micros(next_tick - now));
                } else if now - next_tick > 50_000 {
                    next_tick = now;
                }
                params.period_hint
            }
        };
        let period = period.min(MAXF);

        // 3. Drain the network queue into the jitter buffers.
        queue.drain(|d| {
            let Ok((_, mut r)) = proto::read_header(&d.data[..d.len]) else { return };
            let Ok((h, payload)) = proto::read_audio(&mut r) else { return };
            let s = &mut sources[d.tag as usize];
            if !s.active || h.channels as usize != proto::UPSTREAM_CHANNELS || h.frames as usize != fpp {
                return;
            }
            if shared.clients[d.tag as usize].offset_valid.load(Ordering::Relaxed) {
                let off = shared.clients[d.tag as usize].offset_us.load(Ordering::Relaxed);
                let arrival_pc = d.arrival as i64 - off;
                let one_way = arrival_pc - (h.capture_ts as i64 + h.send_offset_us as i64);
                s.one_way.add(one_way.max(0) as u32);
            }
            let meta = PacketMeta { capture_ts: h.capture_ts, send_offset_us: h.send_offset_us, arrival: d.arrival };
            s.jb.insert(h.seq, meta, payload);
        });

        // 4. Mix every active source.
        let now = now_us();
        let delay_frames = match &dev {
            Some(d) => d.game.delay().unwrap_or(0).max(0),
            // Simulated output: one period queued.
            None => period as i64,
        };
        let measure = dev.is_some() || params.null_audio;
        let ch3 = proto::UPSTREAM_CHANNELS;
        game_acc[..period * 2].iter_mut().for_each(|v| *v = 0);
        chat_acc[..period].iter_mut().for_each(|v| *v = 0);
        for (i, s) in sources.iter_mut().enumerate() {
            if !s.active {
                continue;
            }
            let info = s.jb.read(&mut src_buf[..period * ch3], period, now);
            if shared.clients[i].paused.load(Ordering::Relaxed) {
                continue;
            }
            for f in 0..period {
                game_acc[2 * f] += src_buf[f * ch3] as i32;
                game_acc[2 * f + 1] += src_buf[f * ch3 + 1] as i32;
                chat_acc[f] += src_buf[f * ch3 + 2] as i32;
            }
            // Latency of the first frame of this period.
            let c = &shared.clients[i];
            if let (Some(m), true, true) = (info.meta, c.offset_valid.load(Ordering::Relaxed), measure) {
                let off = c.offset_us.load(Ordering::Relaxed);
                let frame_us = info.frame_offset as i64 * 1_000_000 / rate as i64;
                let alsa_us = delay_frames * 1_000_000 / rate as i64;
                let play_pc = now as i64 + alsa_us - off;
                let total = play_pc - (m.capture_ts as i64 + frame_us);
                let packetize = m.send_offset_us as i64 - frame_us;
                let network = (m.arrival as i64 - off) - (m.capture_ts as i64 + m.send_offset_us as i64);
                let wait = now as i64 - m.arrival as i64;
                if total > 0 && total < 1_000_000 {
                    s.latency.add(total as u32);
                    s.packetize.add(packetize);
                    s.network.add(network);
                    s.jbuf.add(wait);
                    s.alsa.add(alsa_us);
                }
            }
        }

        // 5. Write to the headset.
        let mut lost_device = false;
        if let Some(d) = &dev {
            let has_chat = d.chat.is_some();
            if !has_chat {
                for f in 0..period {
                    game_acc[2 * f] += chat_acc[f];
                    game_acc[2 * f + 1] += chat_acc[f];
                }
            }
            game_lim.process(&game_acc[..period * 2], &mut game_mix[..period * 2], 2);
            let gch = d.game.channels as usize;
            let gout = to_device(&game_mix[..period * 2], 2, gch, &mut dev_out);
            match write_all(&d.game, &dev_out[..gout]) {
                Ok(()) => {}
                Err(XferError::Xrun) => underruns += 1,
                Err(XferError::Again) => {}
                Err(XferError::Fatal(_)) => lost_device = true,
            }
            if let Some(c) = &d.chat {
                chat_lim.process(&chat_acc[..period], &mut chat_mix[..period], 1);
                let n = to_device(&chat_mix[..period], 1, c.channels as usize, &mut dev_out);
                match c.write(&dev_out[..n]) {
                    Err(XferError::Fatal(_)) => lost_device = true,
                    Err(XferError::Xrun) => underruns += 1,
                    _ => {}
                }
            }
            // 6. Microphone → every connected PC.
            if let Some(m) = &d.mic {
                let mch = m.channels as usize;
                loop {
                    let want = (mic_frames_per_packet - mic_fill).min(MAXF);
                    match m.read(&mut mic_raw[..want * mch]) {
                        Ok(0) => break,
                        Ok(n) => {
                            for f in 0..n {
                                let v = if mch == 1 {
                                    mic_raw[f] as i32
                                } else {
                                    (mic_raw[f * mch] as i32 + mic_raw[f * mch + 1] as i32) / 2
                                };
                                mic_pkt[mic_fill + f] = v as i16;
                            }
                            mic_fill += n;
                            if mic_fill == mic_frames_per_packet {
                                let pending = m.delay().unwrap_or(0).max(0) as u64;
                                let age = (pending + mic_fill as u64) * 1_000_000 / mic_rate as u64;
                                let h = proto::AudioHeader {
                                    seq: mic_seq,
                                    capture_ts: now_us().saturating_sub(age),
                                    send_offset_us: (mic_fill as u64 * 1_000_000 / mic_rate as u64) as u16,
                                    codec: proto::Codec::Pcm16 as u8,
                                    channels: 1,
                                    frames: mic_fill as u16,
                                    sample_rate: mic_rate,
                                };
                                mic_seq = mic_seq.wrapping_add(1);
                                for s in sources.iter().filter(|s| s.active) {
                                    if let Some(a) = s.addr {
                                        let n = proto::write_audio(&mut out, Kind::Mic, s.session, &h, &mic_pkt[..mic_fill]);
                                        let _ = sock.send_to(&out[..n], a);
                                    }
                                }
                                mic_fill = 0;
                            }
                        }
                        Err(XferError::Again) => break,
                        Err(XferError::Xrun) => {
                            mic_overruns += 1;
                            break;
                        }
                        Err(XferError::Fatal(_)) => {
                            lost_device = true;
                            break;
                        }
                    }
                }
            }
        }
        if lost_device {
            drop_device(&mut dev, &shared, "Headset unplugged or failed");
        }

        // 7. Statistics, twice per second.
        let now = now_us();
        if now - last_report >= 500_000 {
            last_report = now;
            status_clients.clear();
            let n_clients = sources.iter().filter(|s| s.active).count() as u8;
            for (i, s) in sources.iter_mut().enumerate() {
                if !s.active {
                    continue;
                }
                let c = &shared.clients[i];
                let st = &mut stats_buf;
                st.samples = s.latency.count;
                st.latency_avg_us = s.latency.avg();
                st.latency_min_us = s.latency.min();
                st.latency_max_us = s.latency.max();
                st.latency_p99_us = s.latency.percentile(99);
                st.packetize_us = s.packetize.get();
                st.network_us = s.network.get();
                st.jitter_buffer_us = s.jbuf.get();
                st.alsa_buffer_us = s.alsa.get();
                st.jitter_us = s.one_way.percentile(99).saturating_sub(s.one_way.min());
                st.target_margin_us = (s.jb.margin_frames().max(0) as u64 * 1_000_000 / rate as u64) as u32;
                st.packets_received = s.jb.counters.received;
                st.packets_lost = s.jb.counters.lost;
                st.packets_late = s.jb.counters.late;
                st.alsa_underruns = underruns;
                st.mic_overruns = mic_overruns.wrapping_sub(s.mic_overruns_seen);
                st.cpu_permille = shared.cpu_permille.load(Ordering::Relaxed);
                st.link = shared.link.load(Ordering::Relaxed);
                st.wifi_dbm = shared.wifi_dbm.load(Ordering::Relaxed) as i16;
                st.wifi_quality = shared.wifi_quality.load(Ordering::Relaxed);
                st.clients = n_clients;
                st.capture_us = c.capture_us.load(Ordering::Relaxed);
                st.server_build = audiorelay_core::BUILD;
                st.headset.clear();
                st.route.clear();
                if let Some(d) = &dev {
                    st.headset.push_str(&d.headset.name);
                    st.route.push_str(&d.headset.route_label());
                }
                if let Some(a) = s.addr {
                    let n = proto::write_stats(&mut out, s.session, st);
                    let _ = sock.send_to(&out[..n], a);
                }
                s.last_stats.clone_from(st);
                s.latency.clear();
                s.one_way.clear();
                s.packetize.clear();
                s.network.clear();
                s.jbuf.clear();
                s.alsa.clear();
            }
            // Publish a text snapshot without ever blocking.
            if let Ok(mut t) = shared.status.try_lock() {
                t.underruns = underruns;
                t.headset.clear();
                t.route.clear();
                t.alsa.clear();
                if let Some(d) = &dev {
                    t.headset.push_str(&d.headset.name);
                    t.route.push_str(&d.headset.route_label());
                    t.alsa = format!(
                        "hw:{} period {} frames, buffer {} frames ({:.1} ms)",
                        d.headset.card,
                        d.game.period,
                        d.game.buffer,
                        d.game.buffer as f64 * 1000.0 / rate as f64
                    );
                }
                t.clients.clear();
                for s in sources.iter().filter(|s| s.active) {
                    t.clients.push(format_client(&s.name, s.addr, &s.last_stats));
                }
            }
        }
    }
}

fn format_client(name: &str, addr: Option<SocketAddr>, s: &proto::Stats) -> String {
    let a = addr.map(|a| a.to_string()).unwrap_or_default();
    if s.samples == 0 {
        return format!("{name} ({a}): connecté, pas d'audio mesuré (synchronisation ou silence)");
    }
    format!(
        "{name} ({a}): latence {:.1} ms (min {:.1}, max {:.1}, p99 {:.1}) = capture Windows {:.1} + mise en paquet {:.1} + réseau {:.1} + tampon {:.1} + ALSA {:.1} | gigue {:.1} ms, marge {:.1} ms | reçus {}, perdus {}, en retard {}",
        (s.latency_avg_us + s.capture_us) as f64 / 1000.0,
        (s.latency_min_us + s.capture_us) as f64 / 1000.0,
        (s.latency_max_us + s.capture_us) as f64 / 1000.0,
        (s.latency_p99_us + s.capture_us) as f64 / 1000.0,
        s.capture_us as f64 / 1000.0,
        s.packetize_us as f64 / 1000.0,
        s.network_us as f64 / 1000.0,
        s.jitter_buffer_us as f64 / 1000.0,
        s.alsa_buffer_us as f64 / 1000.0,
        s.jitter_us as f64 / 1000.0,
        s.target_margin_us as f64 / 1000.0,
        s.packets_received,
        s.packets_lost,
        s.packets_late
    )
}

fn drop_device(dev: &mut Option<Box<Device>>, shared: &Shared, why: &str) {
    if let Some(d) = dev.take() {
        log(&format!("{why}: {}", d.headset.name));
    }
    shared.device_present.store(false, Ordering::Release);
    shared.device_lost.store(true, Ordering::Release);
}

/// Waits until the PCM accepts at least one period (or timeout).
fn wait_writable(p: &Pcm, timeout_ms: i32) -> bool {
    let mut pfd = libc::pollfd { fd: p.fd(), events: libc::POLLOUT, revents: 0 };
    let r = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
    if r > 0 && pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
        // Underrun leaves the PCM in XRUN state with POLLERR: re-prepare.
        let _ = p.prepare();
        return true;
    }
    r > 0
}

fn write_all(p: &Pcm, samples: &[i16]) -> Result<(), XferError> {
    let ch = p.channels as usize;
    let mut done = 0;
    let mut tries = 0;
    while done < samples.len() {
        match p.write(&samples[done..]) {
            Ok(n) => done += n * ch,
            Err(XferError::Again) if tries < 2 => {
                tries += 1;
                wait_writable(p, 10);
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Converts mixed audio (`src_ch` = 1 or 2) to the device channel count.
fn to_device(src: &[i16], src_ch: usize, dev_ch: usize, out: &mut [i16]) -> usize {
    let frames = src.len() / src_ch;
    for f in 0..frames {
        let (l, r) = if src_ch == 1 { (src[f], src[f]) } else { (src[2 * f], src[2 * f + 1]) };
        match dev_ch {
            1 => out[f] = ((l as i32 + r as i32) / 2) as i16,
            _ => {
                out[f * dev_ch] = l;
                out[f * dev_ch + 1] = r;
                for c in 2..dev_ch {
                    out[f * dev_ch + c] = 0;
                }
            }
        }
    }
    frames * dev_ch
}

// ---------------------------------------------------------------------------
// Service entry point.

pub fn run(settings: Settings) -> std::io::Result<()> {
    let _ = now_us();
    if settings.key.is_none() {
        log("No password configured: run `sudo audiorelay install` (or `sudo audiorelay password`). PCs will be refused.");
    }
    if settings.realtime {
        unsafe {
            if libc::mlockall(libc::MCL_CURRENT | libc::MCL_FUTURE) != 0 {
                log("Note: mlockall failed (LimitMEMLOCK); continuing");
            }
        }
    }
    let sock = UdpSocket::bind(("0.0.0.0", settings.port))?;
    set_dscp(&sock);
    let shared = Arc::new(Shared::default());
    let (prod, cons) = spsc::channel(256);
    let (tx, rx) = mpsc::channel::<AudioCmd>();

    log(&format!(
        "AudioRelay {} listening on UDP {} (packets {} µs = {} frames, ALSA period {} µs x {})",
        audiorelay_core::version_string(),
        settings.port,
        settings.packet_us,
        settings.frames_per_packet(),
        settings.alsa_period_us,
        settings.alsa_periods
    ));

    let net = {
        let sock = sock.try_clone()?;
        let s = settings.clone();
        let sh = shared.clone();
        let tx = tx.clone();
        std::thread::Builder::new().name("net".into()).stack_size(512 * 1024).spawn(move || net_thread(sock, s, sh, prod, tx))?
    };
    let audio = {
        let sock = sock.try_clone()?;
        let sh = shared.clone();
        let p = AudioParams {
            fpp: settings.frames_per_packet(),
            period_hint: (settings.alsa_period_us as usize * proto::SAMPLE_RATE as usize / 1_000_000).max(16),
            jitter_min_us: settings.jitter_min_us,
            realtime: settings.realtime,
            null_audio: settings.null_audio,
        };
        std::thread::Builder::new().name("audio".into()).stack_size(512 * 1024).spawn(move || audio_thread(sock, p, sh, cons, rx))?
    };

    // Discovery: mDNS + broadcast beacon.
    let mdns = start_mdns(&settings);
    let beacon = UdpSocket::bind(("0.0.0.0", 0))?;
    beacon.set_broadcast(true).ok();
    let mut bbuf = [0u8; 300];
    let blen = proto::write_beacon(&mut bbuf, settings.port, &settings.name);

    let mut cpu = sysinfo::CpuMeter::default();
    let mut last_detect = Instant::now() - Duration::from_secs(10);
    let mut announced_missing = false;
    let mut tick = 0u64;
    loop {
        let _ = beacon.send_to(&bbuf[..blen], ("255.255.255.255", proto::BEACON_PORT));
        // Hotplug: look for a headset when none is open.
        if !settings.null_audio && !shared.device_present.load(Ordering::Acquire) && last_detect.elapsed() >= Duration::from_secs(1) {
            last_detect = Instant::now();
            shared.device_lost.store(false, Ordering::Release);
            match cards::detect(&settings.profiles) {
                Some(h) => match open_device(&h, &settings) {
                    Ok(d) => {
                        shared.device_present.store(true, Ordering::Release);
                        let _ = tx.send(AudioCmd::Device(Box::new(d)));
                        announced_missing = false;
                    }
                    Err(e) => log(&format!("Cannot open {} (hw:{}): {e}", h.name, h.card)),
                },
                None => {
                    if !announced_missing {
                        log("No USB headset found; waiting for one to be plugged in");
                        announced_missing = true;
                    }
                }
            }
        }
        if tick % 2 == 0 {
            shared.cpu_permille.store(cpu.sample(), Ordering::Relaxed);
            let li = sysinfo::link_info();
            shared.link.store(li.link, Ordering::Relaxed);
            shared.wifi_dbm.store(li.dbm as i64, Ordering::Relaxed);
            shared.wifi_quality.store(li.quality, Ordering::Relaxed);
            if !settings.null_audio {
                write_status_file(&settings, &shared);
            }
        }
        tick += 1;
        std::thread::sleep(Duration::from_millis(500));
        if net.is_finished() || audio.is_finished() {
            drop(mdns);
            return Err(std::io::Error::other("a worker thread stopped"));
        }
    }
}

fn start_mdns(settings: &Settings) -> Option<mdns_sd::ServiceDaemon> {
    let daemon = match mdns_sd::ServiceDaemon::new() {
        Ok(d) => d,
        Err(e) => {
            log(&format!("mDNS unavailable ({e}); broadcast beacon only"));
            return None;
        }
    };
    let host = format!("{}.local.", settings.name);
    let props = [("proto", proto::PROTOCOL_VERSION.to_string()), ("build", audiorelay_core::BUILD.to_string())];
    match mdns_sd::ServiceInfo::new(proto::SERVICE_TYPE, &settings.name, &host, "", settings.port, &props[..]) {
        Ok(info) => {
            if let Err(e) = daemon.register(info.enable_addr_auto()) {
                log(&format!("mDNS registration failed: {e}"));
            }
        }
        Err(e) => log(&format!("mDNS service info error: {e}")),
    }
    Some(daemon)
}

fn write_status_file(settings: &Settings, shared: &Shared) {
    let Ok(t) = shared.status.lock().map(|t| t.clone()) else { return };
    let link = match shared.link.load(Ordering::Relaxed) {
        proto::LINK_ETHERNET => "Ethernet".to_string(),
        proto::LINK_WIFI => {
            let dbm = shared.wifi_dbm.load(Ordering::Relaxed);
            let q = shared.wifi_quality.load(Ordering::Relaxed);
            if q == 255 { "Wi-Fi".to_string() } else { format!("Wi-Fi, signal {dbm} dBm, qualité {q} %") }
        }
        _ => "inconnu".to_string(),
    };
    let mut s = String::new();
    s.push_str(&format!("AudioRelay {}\n", audiorelay_core::version_string()));
    s.push_str(&format!("Nom réseau      : {} (UDP {})\n", settings.name, settings.port));
    s.push_str(&format!("Mot de passe    : {}\n", if settings.key.is_some() { "configuré" } else { "AUCUN (lancez sudo audiorelay password)" }));
    s.push_str(&format!("Casque          : {}\n", if t.headset.is_empty() { "aucun casque USB détecté".to_string() } else { format!("{} ({})", t.headset, t.route) }));
    if !t.alsa.is_empty() {
        s.push_str(&format!("ALSA            : {}\n", t.alsa));
    }
    s.push_str(&format!("Coupures ALSA   : {}\n", t.underruns));
    s.push_str(&format!("CPU             : {:.1} %\n", shared.cpu_permille.load(Ordering::Relaxed) as f64 / 10.0));
    s.push_str(&format!("Réseau          : {link}\n"));
    s.push_str(&format!("PC connectés    : {}\n", t.clients.len()));
    for c in &t.clients {
        s.push_str(&format!("  - {c}\n"));
    }
    s.push_str(&format!("Mis à jour      : {} s après le démarrage\n", now_us() / 1_000_000));
    let _ = std::fs::create_dir_all("/run/audiorelay");
    let tmp = format!("{STATUS_PATH}.tmp");
    if std::fs::write(&tmp, s).is_ok() {
        let _ = std::fs::rename(&tmp, STATUS_PATH);
    }
}

#[allow(dead_code)]
fn _assert_send() {
    fn is_send<T: Send>() {}
    is_send::<Device>();
    is_send::<AudioCmd>();
    let _ = alsa::device_path;
}
