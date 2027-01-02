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
use audiorelay_core::auth::Key;
use audiorelay_core::codec::{self, Encoder, Unpacker};
use audiorelay_core::server::{net_thread, NetEvent, NetSettings, NetShared, MAX_CLIENTS};
use audiorelay_core::jitter::{JitterBuffer, JitterConfig, PacketMeta};
use audiorelay_core::mix::Limiter;
use audiorelay_core::proto::{self, Kind};
use audiorelay_core::spsc;
use audiorelay_core::stats::{Avg, LatencyWindow};
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU16, AtomicU32, AtomicU8, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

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
    /// Periods that repeated underruns may add to the output buffer.
    pub max_extra_periods: u32,
    /// Periods in the microphone buffer. It is read as soon as it fills:
    /// a longer one costs no latency, it only survives a longer stall.
    pub mic_periods: u32,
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


#[derive(Default)]
pub struct Shared {
    pub net: NetShared,
    pub device_present: AtomicBool,
    pub device_lost: AtomicBool,
    /// Periods added to the output buffer after repeated underruns.
    pub extra_periods: AtomicU32,
    pub cpu_permille: AtomicU16,
    pub link: AtomicU8,
    pub wifi_dbm: AtomicI64,
    pub wifi_quality: AtomicU8,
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
    Net(NetEvent),
}

impl From<NetEvent> for AudioCmd {
    fn from(e: NetEvent) -> Self {
        AudioCmd::Net(e)
    }
}

pub struct Device {
    pub headset: Headset,
    pub game: Pcm,
    pub chat: Option<Pcm>,
    pub mic: Option<Pcm>,
}

pub fn open_device(h: &Headset, s: &Settings, extra_periods: u32) -> std::io::Result<Device> {
    let periods = s.alsa_periods + extra_periods;
    // The PC applies the Windows volume: the headset stays at 100 %.
    match crate::mixer::max_playback(h.card) {
        Ok(c) if !c.is_empty() => log(&format!("Volume set to 100 % on hw:{}: {}", h.card, c.join(", "))),
        Ok(_) => {}
        Err(e) => log(&format!("Cannot set the volume of hw:{}: {e}", h.card)),
    }
    let period = (s.alsa_period_us as u64 * proto::SAMPLE_RATE as u64 / 1_000_000).max(16) as u32;
    let game = Pcm::open(h.card, h.game.device, Direction::Playback, h.game.channels, proto::SAMPLE_RATE, period, periods, false)?;
    let chat = match &h.chat {
        Some(c) => match Pcm::open(h.card, c.device, Direction::Playback, c.channels, proto::SAMPLE_RATE, period, periods, false) {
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
            match Pcm::open(h.card, m.device, Direction::Capture, m.channels, m.rate, mp, s.mic_periods, false) {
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
// ---------------------------------------------------------------------------
// Audio thread.

struct Source {
    active: bool,
    addr: Option<SocketAddr>,
    session: u32,
    name: String,
    jb: JitterBuffer,
    unpacker: Unpacker,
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
    pub max_extra_periods: u32,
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
            unpacker: Unpacker::upstream(),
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
    // Underruns at the start of the current 10 s window: three in a window
    // and the output keeps one more period queued.
    let mut xrun_seen: u32 = 0;
    let mut xrun_window = now_us();
    let mut xrun_logged = 0u64;
    // Underruns with the loop on time (the only ones a longer buffer cures).
    let mut short_buffer: u32 = 0;
    let mut loop_on_time = false;
    // Figures for the log, to tell a late loop from a late USB driver.
    let mut dg = LoopFigures::default();
    let mut dg_at = now_us();
    let mut dg_prev_loop = 0u64;
    let mut dg_prev_delay = -1i64;
    let mut chat_watch = StallWatch::new(now_us());
    // Chat underruns since the headset was opened or the last quiet 10 s.
    let mut chat_xruns: u32 = 0;
    let mut chat_bursts = BurstWatch::default();
    let mut chat_restarts: u32 = 0;
    let mut mic_overruns: u32 = 0;
    let mut mic_fill = 0usize;
    let mut mic_seq: u32 = 0;
    let mut mic_frames_per_packet = fpp;
    // Compressed microphone, used while a PC sends compressed sound (the
    // PC does that when this side's Wi-Fi is weak).
    let mut mic_enc: Option<Encoder> = None;
    let mut mic_group: Vec<i16> = Vec::with_capacity(codec::MAX_FRAMES);
    let mut mic_group_ts = 0u64;
    let mut compressed_at: Option<u64> = None;
    let mut mic_compressed = false;
    let mut mic_coded = [0u8; 600];
    let mut mic_rate = rate;
    let mut last_report = now_us();
    let mut stats_buf = proto::Stats::default();
    let mut status_clients: Vec<String> = Vec::with_capacity(MAX_CLIENTS);
    let mut next_tick = now_us();

    while !shared.net.stop.load(Ordering::Relaxed) {
        // 1. Commands.
        while let Ok(c) = cmds.try_recv() {
            match c {
                AudioCmd::Device(d) => {
                    log(&format!(
                        "Headset ready: {} [{}], period {} frames, queue {} frames, buffer {} frames",
                        d.headset.name,
                        d.headset.route_label(),
                        d.game.period,
                        d.game.target(),
                        d.game.buffer
                    ));
                    if let Some(m) = &d.mic {
                        mic_rate = m.rate;
                        mic_frames_per_packet = (m.rate as usize * fpp / rate as usize).clamp(8, 1024);
                        let group_us = mic_frames_per_packet as u64 * 4 * 1_000_000 / m.rate.max(1) as u64;
                        mic_enc = if group_us == codec::PACKET_US as u64 { Encoder::new(m.rate, 1, codec::MIC_BITRATE) } else { None };
                    }
                    mic_group.clear();
                    mic_fill = 0;
                    // Queue the fill target of silence so the streams start.
                    d.game.prefill();
                    if let Some(c) = &d.chat {
                        c.prefill();
                    }
                    chat_watch = StallWatch::new(now_us());
                    chat_xruns = 0;
                    xrun_seen = short_buffer;
                    xrun_window = now_us();
                    shared.device_present.store(true, Ordering::Release);
                    dev = Some(d);
                }
                AudioCmd::Net(NetEvent::ClientUp { slot, addr, session, name }) => {
                    let s = &mut sources[slot];
                    s.active = true;
                    s.addr = Some(addr);
                    s.session = session;
                    s.name = name;
                    s.jb.reset();
                    s.jb.counters = Default::default();
                    s.mic_overruns_seen = mic_overruns;
                }
                AudioCmd::Net(NetEvent::ClientDown { slot }) => {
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
                let t0 = now_us();
                let (ready, xrun) = wait_writable(&d.game, 100);
                let t1 = now_us();
                dg.wait_max = dg.wait_max.max(t1 - t0);
                // An underrun after a late loop is ours, not the buffer's:
                // a longer buffer would not have helped.
                loop_on_time = dg_prev_loop != 0 && t1 - dg_prev_loop < 2_500;
                if dg_prev_loop != 0 {
                    dg.gap_max = dg.gap_max.max(t1 - dg_prev_loop);
                }
                dg_prev_loop = t1;
                dg.loops += 1;
                if xrun {
                    underruns += 1;
                    dg.xr_poll += 1;
                    short_buffer += loop_on_time as u32;
                }
                if !ready {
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
            if !s.active {
                return;
            }
            if h.codec == proto::Codec::Opus as u8 {
                compressed_at = Some(d.arrival);
            }
            if shared.net.clients[d.tag as usize].offset_valid.load(Ordering::Relaxed) {
                let off = shared.net.clients[d.tag as usize].offset_us.load(Ordering::Relaxed);
                let arrival_pc = d.arrival as i64 - off;
                let one_way = arrival_pc - (h.capture_ts as i64 + h.send_offset_us as i64);
                s.one_way.add(one_way.max(0) as u32);
            }
            let jb = &mut s.jb;
            s.unpacker.unpack(&h, payload, fpp, |p| {
                let meta = PacketMeta { capture_ts: p.capture_ts, send_offset_us: p.send_offset_us, arrival: d.arrival };
                jb.insert(p.seq, meta, p.payload);
            });
        });

        // 4. Mix every active source.
        let now = now_us();
        let delay_frames = match &dev {
            Some(d) => d.game.delay().unwrap_or(0).max(0),
            // Simulated output: one period queued.
            None => period as i64,
        };
        if dev.is_some() {
            dg.delay_min = dg.delay_min.min(delay_frames);
            dg.delay_max = dg.delay_max.max(delay_frames);
            if dg_prev_delay >= 0 {
                dg.drop_max = dg.drop_max.max(dg_prev_delay - delay_frames);
            }
        }
        let measure = dev.is_some() || params.null_audio;
        let ch3 = proto::UPSTREAM_CHANNELS;
        game_acc[..period * 2].iter_mut().for_each(|v| *v = 0);
        chat_acc[..period].iter_mut().for_each(|v| *v = 0);
        for (i, s) in sources.iter_mut().enumerate() {
            if !s.active {
                continue;
            }
            let info = s.jb.read(&mut src_buf[..period * ch3], period, now);
            if shared.net.clients[i].paused.load(Ordering::Relaxed) {
                continue;
            }
            for f in 0..period {
                game_acc[2 * f] += src_buf[f * ch3] as i32;
                game_acc[2 * f + 1] += src_buf[f * ch3 + 1] as i32;
                chat_acc[f] += src_buf[f * ch3 + 2] as i32;
            }
            // Latency of the first frame of this period.
            let c = &shared.net.clients[i];
            if let (Some(m), true, true) = (info.meta, c.offset_valid.load(Ordering::Relaxed), measure) {
                let off = c.offset_us.load(Ordering::Relaxed);
                let frame_us = info.frame_offset as i64 * 1_000_000 / rate as i64;
                let alsa_us = delay_frames * 1_000_000 / rate as i64;
                let play_pc = now as i64 + alsa_us - off;
                let total = play_pc - (m.capture_ts as i64 + frame_us);
                // A frame sent ahead of its time (see proto::AudioHeader)
                // spent no time in packetization; the time until it is due
                // is not waiting either.
                let ahead = m.send_offset_us as i64 - frame_us;
                let packetize = ahead.max(0);
                let network = (m.arrival as i64 - off) - (m.capture_ts as i64 + m.send_offset_us as i64);
                let wait = now as i64 - m.arrival as i64 + ahead.min(0);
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
        let mut reopen = false;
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
                Err(XferError::Xrun) => {
                    underruns += 1;
                    dg.xr_game += 1;
                    short_buffer += loop_on_time as u32;
                }
                Err(XferError::Again) => {}
                Err(XferError::Fatal(_)) => lost_device = true,
            }
            if let Some(c) = &d.chat {
                chat_lim.process(&chat_acc[..period], &mut chat_mix[..period], 1);
                let n = to_device(&chat_mix[..period], 1, c.channels as usize, &mut dev_out);
                let wrote = c.write(&dev_out[..n]);
                dg.chat_ok += matches!(wrote, Ok(n) if n > 0) as u32;
                // The Chat output has no clock role: if its stream stops
                // taking sound, every write just says "full" and only
                // Chat goes silent.
                match chat_watch.step(now, matches!(wrote, Ok(n) if n > 0)) {
                    Stall::No => {}
                    Stall::Restart => {
                        log(&format!("Chat output stuck for 1 s (queue {:?} of {} frames): restarting it", c.delay(), c.buffer));
                        chat_restarts += 1;
                        if let Err(e) = c.recover() {
                            log(&format!("Cannot restart the Chat output: {e}"));
                        }
                    }
                    Stall::Reopen => {
                        log("Chat output stuck again: reopening the headset");
                        chat_restarts += 1;
                        reopen = true;
                    }
                }
                match wrote {
                    Err(XferError::Fatal(_)) => lost_device = true,
                    Err(XferError::Xrun) => {
                        underruns += 1;
                        dg.xr_chat += 1;
                        short_buffer += loop_on_time as u32;
                        chat_xruns += 1;
                    }
                    _ => {}
                }
                // Seen three times on a NAS: 74 to 1085 underruns in 10 s on
                // Chat alone, then a silent Chat for good although the
                // stream looked alive. Only closing it resets the USB
                // interface.
                if chat_bursts.step(now, chat_xruns) {
                    log(&format!("{chat_xruns} Chat underruns in a row: reopening the headset"));
                    chat_restarts += 1;
                    reopen = true;
                }
            }
            // What is queued right after the write: the next look shows
            // how much the driver took in between.
            dg_prev_delay = d.game.delay().unwrap_or(-1);
            let now_d = now_us();
            if now_d.saturating_sub(dg_at) >= 10_000_000 {
                let chat_refused = d.chat.is_some() && dg.chat_ok < dg.loops / 2;
                if chat_refused || dg.xr_poll + dg.xr_game + dg.xr_chat > 0 || mic_overruns != dg.mic_seen || dg.gap_max > 5_000 {
                    log(&format!(
                        "Audio loop, last 10 s: underruns game {} (seen by poll {}) chat {}, mic overruns {} | {} loops, longest gap {} µs, longest wait {} µs | output queue {}..{} frames (buffer {}), biggest drop between two loops {} frames | Chat took {} writes, queue {:?}",
                        dg.xr_game,
                        dg.xr_poll,
                        dg.xr_chat,
                        mic_overruns.wrapping_sub(dg.mic_seen),
                        dg.loops,
                        dg.gap_max,
                        dg.wait_max,
                        dg.delay_min,
                        dg.delay_max,
                        d.game.buffer,
                        dg.drop_max,
                        dg.chat_ok,
                        d.chat.as_ref().and_then(|c| c.delay())
                    ));
                }
                dg = LoopFigures { mic_seen: mic_overruns, ..Default::default() };
                dg_at = now_d;
            }
            // Underruns that keep coming: this Pi cannot hold so short a
            // buffer. Reopen the output with one more period (heard as
            // 1 ms of latency instead of crackles).
            let now_x = now_us();
            if now_x.saturating_sub(xrun_window) >= 10_000_000 {
                xrun_window = now_x;
                xrun_seen = short_buffer;
                chat_xruns = 0;
            } else if short_buffer.wrapping_sub(xrun_seen) >= 3 && now_x.saturating_sub(xrun_window) >= 500_000 {
                xrun_window = now_x;
                xrun_seen = short_buffer;
                let extra = shared.extra_periods.load(Ordering::Relaxed);
                if extra < params.max_extra_periods {
                    shared.extra_periods.store(extra + 1, Ordering::Relaxed);
                    log(&format!("Output underruns ({underruns} so far): reopening with a buffer of {} periods", d.game.buffer / d.game.period.max(1) + 1));
                    reopen = true;
                } else if now_x.saturating_sub(xrun_logged) >= 60_000_000 {
                    xrun_logged = now_x;
                    log(&format!("Output underruns ({underruns} so far): buffer already at its maximum, {} frames", d.game.buffer));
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
                                let now_m = now_us();
                                let want = mic_enc.is_some() && compressed_at.is_some_and(|t| now_m.saturating_sub(t) < 1_000_000);
                                if want != mic_compressed {
                                    mic_compressed = want;
                                    mic_group.clear();
                                    if let Some(e) = mic_enc.as_mut() {
                                        e.reset();
                                    }
                                    log(if want { "Microphone: compressed (the PC asked for it: weak link)" } else { "Microphone: not compressed any more" });
                                }
                                if let (true, Some(enc)) = (mic_compressed, mic_enc.as_mut()) {
                                    // One packet per 10 ms instead of four.
                                    if mic_group.is_empty() {
                                        mic_group_ts = now_m.saturating_sub(age);
                                    }
                                    mic_group.extend_from_slice(&mic_pkt[..mic_fill]);
                                    mic_fill = 0;
                                    if mic_group.len() >= mic_frames_per_packet * 4 {
                                        if let Some(len) = enc.append(&mic_group, &mut mic_coded, 0) {
                                            let h = proto::AudioHeader {
                                                seq: mic_seq,
                                                capture_ts: mic_group_ts,
                                                send_offset_us: now_us().saturating_sub(mic_group_ts).min(i16::MAX as u64) as i16,
                                                codec: proto::Codec::Opus as u8,
                                                channels: 1,
                                                frames: mic_group.len() as u16,
                                                sample_rate: mic_rate,
                                            };
                                            mic_seq = mic_seq.wrapping_add(1);
                                            for s in sources.iter().filter(|s| s.active) {
                                                if let Some(a) = s.addr {
                                                    let n = proto::write_audio_raw(&mut out, Kind::Mic, s.session, &h, &mic_coded[..len]);
                                                    send_nowait(&sock, &out[..n], a);
                                                }
                                            }
                                        }
                                        mic_group.clear();
                                    }
                                    continue;
                                }
                                let h = proto::AudioHeader {
                                    seq: mic_seq,
                                    capture_ts: now_us().saturating_sub(age),
                                    send_offset_us: (mic_fill as u64 * 1_000_000 / mic_rate as u64).min(i16::MAX as u64) as i16,
                                    codec: proto::Codec::Pcm16 as u8,
                                    channels: 1,
                                    frames: mic_fill as u16,
                                    sample_rate: mic_rate,
                                };
                                mic_seq = mic_seq.wrapping_add(1);
                                for s in sources.iter().filter(|s| s.active) {
                                    if let Some(a) = s.addr {
                                        let n = proto::write_audio(&mut out, Kind::Mic, s.session, &h, &mic_pkt[..mic_fill]);
                                        send_nowait(&sock, &out[..n], a);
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
        } else if reopen {
            drop_device(&mut dev, &shared, "Reopening the output");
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
                let c = &shared.net.clients[i];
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
                    send_nowait(&sock, &out[..n], a);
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
                    if chat_restarts > 0 {
                        t.alsa.push_str(&format!(", Chat relancé {chat_restarts} fois"));
                    }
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

/// Sends from the audio thread without ever waiting: when the Wi-Fi is
/// slow its queue fills up and a plain send blocked the audio loop for up
/// to half a second (measured), which cut the sound. A packet that does
/// not fit is dropped.
fn send_nowait(sock: &UdpSocket, buf: &[u8], to: std::net::SocketAddr) {
    use std::os::fd::AsRawFd;
    let std::net::SocketAddr::V4(a) = to else { return };
    let sa = libc::sockaddr_in {
        sin_family: libc::AF_INET as libc::sa_family_t,
        sin_port: a.port().to_be(),
        sin_addr: libc::in_addr { s_addr: u32::from_ne_bytes(a.ip().octets()) },
        sin_zero: [0; 8],
    };
    unsafe {
        libc::sendto(
            sock.as_raw_fd(),
            buf.as_ptr() as *const libc::c_void,
            buf.len(),
            libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL,
            &sa as *const libc::sockaddr_in as *const libc::sockaddr,
            std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
        );
    }
}

/// Decides when a burst of Chat underruns reopens the headset.
#[derive(Default)]
struct BurstWatch {
    due: bool,
    last: Option<u64>,
}

impl BurstWatch {
    /// Underruns within 10 s that make a burst.
    const COUNT: u32 = 10;
    /// Reopening also cuts Game: not more often than this. A burst that
    /// comes too early is remembered, as Chat may stay silent after it.
    const REST_US: u64 = 10_000_000;

    fn step(&mut self, now: u64, xruns: u32) -> bool {
        self.due |= xruns >= Self::COUNT;
        if !self.due || self.last.is_some_and(|t| now.saturating_sub(t) < Self::REST_US) {
            return false;
        }
        self.due = false;
        self.last = Some(now);
        true
    }
}

#[derive(Debug, PartialEq)]
enum Stall {
    No,
    Restart,
    Reopen,
}

/// Notices an output that accepts no more sound: restart it after a second,
/// reopen the whole headset if it is stuck again within ten.
struct StallWatch {
    last_ok: u64,
    restarted: Option<u64>,
}

impl StallWatch {
    fn new(now: u64) -> StallWatch {
        StallWatch { last_ok: now, restarted: None }
    }
    fn step(&mut self, now: u64, accepted: bool) -> Stall {
        if accepted {
            self.last_ok = now;
        }
        if now.saturating_sub(self.last_ok) < 1_000_000 {
            return Stall::No;
        }
        self.last_ok = now;
        if self.restarted.replace(now).is_some_and(|t| now - t < 10_000_000) { Stall::Reopen } else { Stall::Restart }
    }
}

#[cfg(test)]
mod stall_tests {
    use super::*;

    #[test]
    fn a_burst_reopens_once_and_an_early_one_later() {
        let s = 1_000_000;
        let mut b = BurstWatch::default();
        assert!(!b.step(0, 9));
        assert!(b.step(s, 10));
        assert!(!b.step(3 * s, 12));
        // The burst is over, Chat may be silent: still reopened.
        assert!(!b.step(10 * s, 0));
        assert!(b.step(11 * s, 0));
        assert!(!b.step(60 * s, 0));
    }

    #[test]
    fn restarts_then_reopens_a_stuck_output() {
        let s = 1_000_000;
        let mut w = StallWatch::new(0);
        assert_eq!(w.step(s - 1, true), Stall::No);
        assert_eq!(w.step(2 * s - 2, false), Stall::No);
        assert_eq!(w.step(2 * s, false), Stall::Restart);
        assert_eq!(w.step(2 * s + 1, false), Stall::No);
        assert_eq!(w.step(3 * s, false), Stall::Reopen);
        let mut w = StallWatch::new(0);
        assert_eq!(w.step(s, false), Stall::Restart);
        assert_eq!(w.step(20 * s, true), Stall::No);
        assert_eq!(w.step(21 * s, false), Stall::Restart);
    }
}

/// Ten seconds of the audio loop, for the log.
struct LoopFigures {
    loops: u32,
    gap_max: u64,
    wait_max: u64,
    delay_min: i64,
    delay_max: i64,
    drop_max: i64,
    xr_poll: u32,
    xr_game: u32,
    xr_chat: u32,
    /// Chat writes that were taken; about one per loop is normal.
    chat_ok: u32,
    mic_seen: u32,
}

impl Default for LoopFigures {
    fn default() -> Self {
        LoopFigures { loops: 0, gap_max: 0, wait_max: 0, delay_min: i64::MAX, delay_max: 0, drop_max: 0, xr_poll: 0, xr_game: 0, xr_chat: 0, chat_ok: 0, mic_seen: 0 }
    }
}

fn drop_device(dev: &mut Option<Box<Device>>, shared: &Shared, why: &str) {
    if let Some(d) = dev.take() {
        log(&format!("{why}: {}", d.headset.name));
    }
    shared.device_present.store(false, Ordering::Release);
    shared.device_lost.store(true, Ordering::Release);
}

/// Waits until the PCM accepts at least one period (or timeout).
/// Returns (writable, an underrun was found and repaired).
fn wait_writable(p: &Pcm, timeout_ms: i32) -> (bool, bool) {
    let mut pfd = libc::pollfd { fd: p.fd(), events: libc::POLLOUT, revents: 0 };
    let r = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
    if r > 0 && pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
        // Underrun leaves the PCM in XRUN state with POLLERR: start over.
        let _ = p.recover();
        return (true, true);
    }
    (r > 0, false)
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
                let _ = wait_writable(p, 10);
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

/// A PC asked for a restart: systemd starts the service again
/// (`Restart=always`), and the headset is opened from scratch.
fn restart() {
    std::process::exit(0);
}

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
        std::thread::Builder::new().name("net".into()).stack_size(512 * 1024).spawn(move || {
            if s.realtime && !set_realtime(70) {
                log("Note: could not set real-time priority for the network thread");
            }
            let ns = NetSettings { key: s.key, name: s.name.clone(), frames_per_packet: s.frames_per_packet() as u16, on_restart: Some(restart) };
            net_thread(sock, ns, &sh.net, prod, tx, now_us, log)
        })?
    };
    let audio = {
        let sock = sock.try_clone()?;
        let sh = shared.clone();
        let p = AudioParams {
            fpp: settings.frames_per_packet(),
            period_hint: (settings.alsa_period_us as usize * proto::SAMPLE_RATE as usize / 1_000_000).max(16),
            jitter_min_us: settings.jitter_min_us,
            max_extra_periods: settings.max_extra_periods,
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

    let mut cpu = sysinfo::CpuMeter::default();
    let mut last_detect = Instant::now() - Duration::from_secs(10);
    let mut missing = String::new();
    let mut wifi_prev: Option<sysinfo::WifiStation> = None;
    let mut tick = 0u64;
    loop {
        // Tells whether a headset is here: PCs prefer such a receiver.
        let blen = proto::write_beacon(&mut bbuf, settings.port, &settings.name, shared.device_present.load(Ordering::Acquire));
        let _ = beacon.send_to(&bbuf[..blen], ("255.255.255.255", proto::BEACON_PORT));
        // Hotplug: look for a headset when none is open.
        if !settings.null_audio && !shared.device_present.load(Ordering::Acquire) && last_detect.elapsed() >= Duration::from_secs(1) {
            last_detect = Instant::now();
            shared.device_lost.store(false, Ordering::Release);
            match cards::detect(&settings.profiles) {
                Some(h) => match open_device(&h, &settings, shared.extra_periods.load(Ordering::Relaxed)) {
                    Ok(d) => {
                        shared.device_present.store(true, Ordering::Release);
                        let _ = tx.send(AudioCmd::Device(Box::new(d)));
                        missing.clear();
                    }
                    Err(e) => log(&format!("Cannot open {} (hw:{}): {e}", h.name, h.card)),
                },
                None => {
                    let why = cards::explain_missing();
                    if why != missing {
                        log(&format!("No usable USB headset ({why}); waiting for one to be plugged in"));
                        missing = why;
                    }
                }
            }
        }
        // The Wi-Fi signal only every 10 s: reading it makes the driver
        // ask the chip, and on a Pi that holds up the packets meanwhile
        // (suspected cause of 10-30 ms of jitter with a perfect signal).
        if tick % 20 == 0 {
            let li = sysinfo::link_info();
            shared.link.store(li.link, Ordering::Relaxed);
            shared.wifi_dbm.store(li.dbm as i64, Ordering::Relaxed);
            shared.wifi_quality.store(li.quality, Ordering::Relaxed);
        }
        if tick % 2 == 0 {
            shared.cpu_permille.store(cpu.sample(), Ordering::Relaxed);
            if !settings.null_audio {
                write_status_file(&settings, &shared);
            }
        }
        // Wi-Fi figures in the log every 30 s while a PC is connected: a
        // change of access point, retries and losses explain most cuts.
        if tick % 60 == 30 && !settings.null_audio && !shared.status.lock().map(|s| s.clients.is_empty()).unwrap_or(true) {
            if let Some(w) = sysinfo::wifi_station() {
                let p = wifi_prev.as_ref().filter(|p| p.ap == w.ap);
                let d = |now: u64, before: Option<u64>| before.map(|b| now.saturating_sub(b)).unwrap_or(0);
                log(&format!(
                    "Wi-Fi, last 30 s: access point {}{}, signal {} dBm, tx {}, rx {}, retries {}, failed {}, beacons lost {}",
                    w.ap,
                    if wifi_prev.as_ref().is_some_and(|p| p.ap != w.ap) { " (CHANGED)" } else { "" },
                    w.signal,
                    w.tx_bitrate,
                    w.rx_bitrate,
                    d(w.tx_retries, p.map(|p| p.tx_retries)),
                    d(w.tx_failed, p.map(|p| p.tx_failed)),
                    d(w.beacon_loss, p.map(|p| p.beacon_loss)),
                ));
                wifi_prev = Some(w);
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
