//! Platform-independent part of the Android receiver: the network thread
//! (shared with the Pi through `audiorelay_core::server`), the renderer that
//! the AAudio data callback drives, discovery beacons and the status text.
//!
//! ```text
//!  UDP ──► net thread ──(lock-free queue)──► Renderer::render() ──► AAudio output
//!                                               (AAudio callback)     (USB headset)
//!                                     AAudio input (mic) ──► UDP to every PC
//! ```
//!
//! `render` runs on the AAudio callback thread: no allocation, no lock (only
//! `try_lock` for the status snapshot), no logging.

use audiorelay_core::auth::Key;
use audiorelay_core::jitter::{JitterBuffer, JitterConfig, PacketMeta};
use audiorelay_core::mix::Limiter;
use audiorelay_core::proto::{self, Kind};
use audiorelay_core::server::{self, NetEvent, NetSettings, NetShared, MAX_CLIENTS};
use audiorelay_core::spsc;
use audiorelay_core::stats::{Avg, LatencyWindow};
use std::collections::VecDeque;
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicI64, AtomicU16, AtomicU32, AtomicU8, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

/// Largest number of frames handled in one `render` call.
pub const MAX_FRAMES: usize = 4096;
/// Marks an unknown AAudio timestamp anchor.
pub const NO_ANCHOR: i64 = i64::MIN;

/// CLOCK_MONOTONIC in µs: the same clock AAudio timestamps use.
pub fn now_us() -> u64 {
    now_ns() / 1000
}

pub fn now_ns() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
}

#[derive(Debug, Clone)]
pub struct Config {
    pub key: Option<Key>,
    pub name: String,
    pub port: u16,
    /// Upstream packet duration (1000–5000 µs).
    pub packet_us: u32,
    pub jitter_min_us: u32,
    /// Share of packets the jitter margin covers (per mille, 990 = p99).
    pub coverage_permille: u32,
}

impl Config {
    pub fn frames_per_packet(&self) -> usize {
        (self.packet_us.clamp(1000, 5000) as u64 * proto::SAMPLE_RATE as u64 / 1_000_000) as usize
    }
}

/// Description of the open audio streams, written by the stream controller.
#[derive(Default, Clone)]
pub struct StreamInfo {
    /// Output device name ("" = none open).
    pub output: String,
    pub output_detail: String,
    pub mic: String,
    pub mic_detail: String,
    /// Last error opening the streams ("" = none).
    pub error: String,
}

#[derive(Default, Clone)]
pub struct Snapshot {
    pub clients: Vec<String>,
}

pub struct Shared {
    pub net: NetShared,
    /// Presentation time (CLOCK_MONOTONIC ns) of output frame 0, from
    /// `AAudioStream_getTimestamp`; NO_ANCHOR when not available.
    pub out_anchor_ns: AtomicI64,
    /// Capture time of input frame 0 (ns), NO_ANCHOR when not available.
    pub in_anchor_ns: AtomicI64,
    /// Output latency estimate (µs) used while there is no timestamp.
    pub out_fallback_us: AtomicU32,
    /// Output underruns (AAudio XRun count) since start.
    pub underruns: AtomicU32,
    pub mic_overruns: AtomicU32,
    pub cpu_permille: AtomicU16,
    pub link: AtomicU8,
    pub wifi_dbm: AtomicI64,
    pub wifi_quality: AtomicU8,
    /// Best current latency of a connected PC (µs, capture included), 0 = none.
    pub latency_us: AtomicU32,
    pub clients: AtomicU8,
    pub streams: Mutex<StreamInfo>,
    pub snapshot: Mutex<Snapshot>,
    pub logs: Mutex<VecDeque<String>>,
    pub config: Config,
}

impl Shared {
    pub fn new(config: Config) -> Self {
        Shared {
            net: NetShared::default(),
            out_anchor_ns: AtomicI64::new(NO_ANCHOR),
            in_anchor_ns: AtomicI64::new(NO_ANCHOR),
            out_fallback_us: AtomicU32::new(0),
            underruns: AtomicU32::new(0),
            mic_overruns: AtomicU32::new(0),
            cpu_permille: AtomicU16::new(0),
            link: AtomicU8::new(proto::LINK_UNKNOWN),
            wifi_dbm: AtomicI64::new(0),
            wifi_quality: AtomicU8::new(255),
            latency_us: AtomicU32::new(0),
            clients: AtomicU8::new(0),
            streams: Mutex::new(StreamInfo::default()),
            snapshot: Mutex::new(Snapshot::default()),
            logs: Mutex::new(VecDeque::new()),
            config,
        }
    }
}

// ---------------------------------------------------------------------------
// Logging: platform log + the last lines kept for the app screen.

static LOG_SINK: Mutex<Option<Arc<Shared>>> = Mutex::new(None);

pub fn log(msg: &str) {
    crate::platform_log(msg);
    if let Ok(g) = LOG_SINK.lock() {
        if let Some(s) = g.as_ref() {
            if let Ok(mut l) = s.logs.lock() {
                let secs = now_us() / 1_000_000;
                l.push_back(format!(
                    "[{:02}:{:02}:{:02}] {msg}",
                    secs / 3600 % 100,
                    secs / 60 % 60,
                    secs % 60
                ));
                while l.len() > 25 {
                    l.pop_front();
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Renderer (AAudio data callback).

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
    output: Avg,
    mic_overruns_seen: u32,
    last_stats: proto::Stats,
    /// Largest delay excess of the last report window (µs).
    last_max_excess: u32,
}

pub struct Renderer {
    shared: Arc<Shared>,
    sock: UdpSocket,
    queue: spsc::Consumer,
    events: mpsc::Receiver<NetEvent>,
    sources: Vec<Source>,
    fpp: usize,
    src_buf: Vec<i16>,
    acc: Vec<i32>,
    mix: Vec<i16>,
    limiter: Limiter,
    /// Frames handed to the output stream since it was (re)opened.
    written: u64,
    out_rate: u32,
    // Microphone.
    mic_ch: usize,
    mic_rate: u32,
    mic_fpp: usize,
    mic_raw: Vec<i16>,
    mic_pkt: Vec<i16>,
    mic_fill: usize,
    /// Input frames read since the input stream was (re)opened.
    mic_read: u64,
    /// Input frame index of the first frame in `mic_pkt`.
    mic_first: u64,
    mic_seq: u32,
    out: Vec<u8>,
    stats: proto::Stats,
    last_report: u64,
    pub headset_label: String,
    /// Output stream summary sent to the PCs ("Android, 2 canaux, …").
    pub route_label: String,
}

/// Fixed one-period output latency used by the simulator (no device).
pub enum OutputLatency {
    /// From the AAudio timestamp anchor (or the fallback estimate).
    Stream,
    Fixed(u32),
}

impl Renderer {
    fn new(
        shared: Arc<Shared>,
        sock: UdpSocket,
        queue: spsc::Consumer,
        events: mpsc::Receiver<NetEvent>,
    ) -> Self {
        let rate = proto::SAMPLE_RATE;
        let fpp = shared.config.frames_per_packet();
        let jmin = shared.config.jitter_min_us;
        let sources = (0..MAX_CLIENTS)
            .map(|_| Source {
                active: false,
                addr: None,
                session: 0,
                name: String::with_capacity(64),
                jb: JitterBuffer::new(JitterConfig {
                    coverage_permille: shared.config.coverage_permille,
                    ..JitterConfig::new(proto::UPSTREAM_CHANNELS, fpp, rate, jmin)
                }),
                latency: LatencyWindow::new(),
                one_way: LatencyWindow::new(),
                packetize: Avg::default(),
                network: Avg::default(),
                jbuf: Avg::default(),
                output: Avg::default(),
                mic_overruns_seen: 0,
                last_stats: proto::Stats::default(),
                last_max_excess: 0,
            })
            .collect();
        Renderer {
            shared,
            sock,
            queue,
            events,
            sources,
            fpp,
            src_buf: vec![0; MAX_FRAMES * proto::UPSTREAM_CHANNELS],
            acc: vec![0; MAX_FRAMES * 2],
            mix: vec![0; MAX_FRAMES * 2],
            limiter: Limiter::new(rate),
            written: 0,
            out_rate: rate,
            mic_ch: 0,
            mic_rate: rate,
            mic_fpp: fpp,
            mic_raw: vec![0; MAX_FRAMES * 2],
            mic_pkt: vec![0; 4096],
            mic_fill: 0,
            mic_read: 0,
            mic_first: 0,
            mic_seq: 0,
            out: vec![0; proto::MAX_PACKET],
            stats: proto::Stats::default(),
            last_report: 0,
            headset_label: String::new(),
            route_label: "Android, Game + Chat mélangés".into(),
        }
    }

    /// Called (with no stream running) before an output stream starts.
    pub fn output_started(&mut self, rate: u32) {
        self.written = 0;
        self.out_rate = rate;
        for s in self.sources.iter_mut() {
            s.jb.reset();
        }
    }

    /// Called (with no stream running) when the microphone stream changes.
    /// `channels` = 0 disables the microphone.
    pub fn mic_started(&mut self, rate: u32, channels: usize) {
        self.mic_ch = channels.min(2);
        self.mic_rate = rate.max(8000);
        self.mic_fpp =
            (self.mic_rate as usize * self.fpp / proto::SAMPLE_RATE as usize).clamp(8, 1024);
        self.mic_fill = 0;
        self.mic_read = 0;
    }

    pub fn mic_channels(&self) -> usize {
        self.mic_ch
    }

    /// Produces `frames` interleaved frames of `out_ch` channels. `mic` reads
    /// up to `buf.len() / mic_channels()` frames without blocking and returns
    /// how many it read (negative = overrun/error).
    pub fn render(
        &mut self,
        out: &mut [i16],
        out_ch: usize,
        frames: usize,
        latency: OutputLatency,
        mic: &mut dyn FnMut(&mut [i16]) -> i64,
    ) {
        let frames = frames.min(MAX_FRAMES);
        let rate = proto::SAMPLE_RATE;
        let now = now_us();
        let shared = &*self.shared;

        // 1. Client table changes.
        while let Ok(e) = self.events.try_recv() {
            match e {
                NetEvent::ClientUp {
                    slot,
                    addr,
                    session,
                    name,
                } => {
                    let s = &mut self.sources[slot];
                    s.active = true;
                    s.addr = Some(addr);
                    s.session = session;
                    s.name = name;
                    s.jb.reset();
                    s.jb.counters = Default::default();
                    s.mic_overruns_seen = shared.mic_overruns.load(Ordering::Relaxed);
                }
                NetEvent::ClientDown { slot } => {
                    let s = &mut self.sources[slot];
                    s.active = false;
                    s.addr = None;
                    s.jb.reset();
                }
            }
        }

        // 2. Network queue → jitter buffers.
        let fpp = self.fpp;
        let sources = &mut self.sources;
        self.queue.drain(|d| {
            let Ok((_, mut r)) = proto::read_header(&d.data[..d.len]) else {
                return;
            };
            let Ok((h, payload)) = proto::read_audio(&mut r) else {
                return;
            };
            let i = d.tag as usize;
            let s = &mut sources[i];
            if !s.active
                || h.channels as usize != proto::UPSTREAM_CHANNELS
                || h.frames as usize != fpp
            {
                return;
            }
            let c = &shared.net.clients[i];
            if c.offset_valid.load(Ordering::Relaxed) {
                let off = c.offset_us.load(Ordering::Relaxed);
                let one_way =
                    (d.arrival as i64 - off) - (h.capture_ts as i64 + h.send_offset_us as i64);
                s.one_way.add(one_way.max(0) as u32);
            }
            s.jb.insert(
                h.seq,
                PacketMeta {
                    capture_ts: h.capture_ts,
                    send_offset_us: h.send_offset_us,
                    arrival: d.arrival,
                },
                payload,
            );
        });

        // 3. When will the first frame of this period be heard?
        let out_us: i64 = match latency {
            OutputLatency::Fixed(us) => us as i64,
            OutputLatency::Stream => {
                let a = shared.out_anchor_ns.load(Ordering::Relaxed);
                if a != NO_ANCHOR {
                    let present_ns =
                        a as i128 + self.written as i128 * 1_000_000_000 / self.out_rate as i128;
                    (present_ns / 1000) as i64 - now as i64
                } else {
                    shared.out_fallback_us.load(Ordering::Relaxed) as i64
                }
            }
        }
        .max(0);

        // 4. Mix: Game L/R plus Chat into both ears (Android opens one output).
        let ch3 = proto::UPSTREAM_CHANNELS;
        self.acc[..frames * 2].iter_mut().for_each(|v| *v = 0);
        for (i, s) in self.sources.iter_mut().enumerate() {
            if !s.active {
                continue;
            }
            let info = s.jb.read(&mut self.src_buf[..frames * ch3], frames, now);
            let c = &shared.net.clients[i];
            if c.paused.load(Ordering::Relaxed) {
                continue;
            }
            for f in 0..frames {
                let chat = self.src_buf[f * ch3 + 2] as i32;
                self.acc[2 * f] += self.src_buf[f * ch3] as i32 + chat;
                self.acc[2 * f + 1] += self.src_buf[f * ch3 + 1] as i32 + chat;
            }
            if let (Some(m), true) = (info.meta, c.offset_valid.load(Ordering::Relaxed)) {
                let off = c.offset_us.load(Ordering::Relaxed);
                let frame_us = info.frame_offset as i64 * 1_000_000 / rate as i64;
                let play_pc = now as i64 + out_us - off;
                let total = play_pc - (m.capture_ts as i64 + frame_us);
                if total > 0 && total < 1_000_000 {
                    s.latency.add(total as u32);
                    // A frame sent ahead of its time (see proto::AudioHeader)
                    // spent no time in packetization; the time until it is
                    // due is not waiting either.
                    let ahead = m.send_offset_us as i64 - frame_us;
                    s.packetize.add(ahead.max(0));
                    s.network.add(
                        (m.arrival as i64 - off) - (m.capture_ts as i64 + m.send_offset_us as i64),
                    );
                    s.jbuf.add(now as i64 - m.arrival as i64 + ahead.min(0));
                    s.output.add(out_us);
                }
            }
        }
        self.limiter
            .process(&self.acc[..frames * 2], &mut self.mix[..frames * 2], 2);
        to_device(&self.mix[..frames * 2], out_ch, &mut out[..frames * out_ch]);
        self.written += frames as u64;

        // 5. Microphone → every connected PC.
        if self.mic_ch > 0 {
            self.capture_mic(mic);
        }

        // 6. Statistics, twice per second.
        if now.saturating_sub(self.last_report) >= 500_000 {
            self.last_report = now;
            self.report();
        }
    }

    fn capture_mic(&mut self, mic: &mut dyn FnMut(&mut [i16]) -> i64) {
        let mch = self.mic_ch;
        let shared = &*self.shared;
        loop {
            let want = self.mic_fpp - self.mic_fill;
            let n = mic(&mut self.mic_raw[..want * mch]);
            if n < 0 {
                shared.mic_overruns.fetch_add(1, Ordering::Relaxed);
                break;
            }
            let n = n as usize;
            if n == 0 {
                break;
            }
            if self.mic_fill == 0 {
                self.mic_first = self.mic_read;
            }
            for f in 0..n {
                let v = if mch == 1 {
                    self.mic_raw[f] as i32
                } else {
                    (self.mic_raw[2 * f] as i32 + self.mic_raw[2 * f + 1] as i32) / 2
                };
                self.mic_pkt[self.mic_fill + f] = v as i16;
            }
            self.mic_fill += n;
            self.mic_read += n as u64;
            if self.mic_fill == self.mic_fpp {
                let now = now_us();
                let a = shared.in_anchor_ns.load(Ordering::Relaxed);
                let capture_ts = if a != NO_ANCHOR {
                    ((a as i128 + self.mic_first as i128 * 1_000_000_000 / self.mic_rate as i128)
                        / 1000)
                        .clamp(0, now as i128) as u64
                } else {
                    now.saturating_sub(self.mic_fill as u64 * 1_000_000 / self.mic_rate as u64)
                };
                let h = proto::AudioHeader {
                    seq: self.mic_seq,
                    capture_ts,
                    send_offset_us: now.saturating_sub(capture_ts).min(i16::MAX as u64) as i16,
                    codec: proto::Codec::Pcm16 as u8,
                    channels: 1,
                    frames: self.mic_fill as u16,
                    sample_rate: self.mic_rate,
                };
                self.mic_seq = self.mic_seq.wrapping_add(1);
                for s in self.sources.iter().filter(|s| s.active) {
                    if let Some(addr) = s.addr {
                        let n = proto::write_audio(
                            &mut self.out,
                            Kind::Mic,
                            s.session,
                            &h,
                            &self.mic_pkt[..self.mic_fill],
                        );
                        let _ = self.sock.send_to(&self.out[..n], addr);
                    }
                }
                self.mic_fill = 0;
            }
            if n < want {
                break;
            }
        }
    }

    fn report(&mut self) {
        let shared = &*self.shared;
        let rate = proto::SAMPLE_RATE;
        let n_clients = self.sources.iter().filter(|s| s.active).count() as u8;
        shared.clients.store(n_clients, Ordering::Relaxed);
        let mut best = 0u32;
        for (i, s) in self.sources.iter_mut().enumerate() {
            if !s.active {
                continue;
            }
            let c = &shared.net.clients[i];
            let st = &mut self.stats;
            st.samples = s.latency.count;
            st.latency_avg_us = s.latency.avg();
            st.latency_min_us = s.latency.min();
            st.latency_max_us = s.latency.max();
            st.latency_p99_us = s.latency.percentile(99);
            st.packetize_us = s.packetize.get();
            st.network_us = s.network.get();
            st.jitter_buffer_us = s.jbuf.get();
            st.alsa_buffer_us = s.output.get();
            st.jitter_us = s.one_way.percentile(99).saturating_sub(s.one_way.min());
            st.target_margin_us =
                (s.jb.margin_frames().max(0) as u64 * 1_000_000 / rate as u64) as u32;
            st.packets_received = s.jb.counters.received;
            st.packets_lost = s.jb.counters.lost;
            st.packets_late = s.jb.counters.late;
            st.alsa_underruns = shared.underruns.load(Ordering::Relaxed);
            st.mic_overruns = shared
                .mic_overruns
                .load(Ordering::Relaxed)
                .wrapping_sub(s.mic_overruns_seen);
            st.cpu_permille = shared.cpu_permille.load(Ordering::Relaxed);
            st.link = shared.link.load(Ordering::Relaxed);
            st.wifi_dbm = shared.wifi_dbm.load(Ordering::Relaxed) as i16;
            st.wifi_quality = shared.wifi_quality.load(Ordering::Relaxed);
            st.clients = n_clients;
            st.capture_us = c.capture_us.load(Ordering::Relaxed);
            st.server_build = audiorelay_core::BUILD;
            st.headset.clear();
            st.route.clear();
            st.headset.push_str(&self.headset_label);
            st.route.push_str(&self.route_label);
            if st.samples > 0 {
                let total = st.latency_avg_us + st.capture_us;
                if best == 0 || total < best {
                    best = total;
                }
            }
            if let Some(a) = s.addr {
                let n = proto::write_stats(&mut self.out, s.session, st);
                let _ = self.sock.send_to(&self.out[..n], a);
            }
            s.last_stats.clone_from(st);
            s.last_max_excess = s.jb.counters.max_excess_us;
            s.jb.counters.max_excess_us = 0;
            s.latency.clear();
            s.one_way.clear();
            s.packetize.clear();
            s.network.clear();
            s.jbuf.clear();
            s.output.clear();
        }
        shared.latency_us.store(best, Ordering::Relaxed);
        if let Ok(mut t) = shared.snapshot.try_lock() {
            t.clients.clear();
            for s in self.sources.iter().filter(|s| s.active) {
                let mut c = format_client(&s.name, s.addr, &s.last_stats);
                c.push_str(&format!(
                    "\n  Pics réseau (> 15 ms) : {} depuis la connexion, pire retard des 0,5 s : {} ms",
                    s.jb.counters.spikes,
                    ms(s.last_max_excess)
                ));
                t.clients.push(c);
            }
        }
    }
}

/// Stereo → device channel layout.
fn to_device(stereo: &[i16], dev_ch: usize, out: &mut [i16]) {
    let frames = stereo.len() / 2;
    match dev_ch {
        2 => out[..frames * 2].copy_from_slice(stereo),
        1 => {
            for f in 0..frames {
                out[f] = ((stereo[2 * f] as i32 + stereo[2 * f + 1] as i32) / 2) as i16;
            }
        }
        _ => {
            for f in 0..frames {
                out[f * dev_ch] = stereo[2 * f];
                out[f * dev_ch + 1] = stereo[2 * f + 1];
                for c in 2..dev_ch {
                    out[f * dev_ch + c] = 0;
                }
            }
        }
    }
}

fn ms(us: u32) -> String {
    format!("{:.1}", us as f64 / 1000.0)
}

fn format_client(name: &str, addr: Option<SocketAddr>, s: &proto::Stats) -> String {
    let a = addr.map(|a| a.ip().to_string()).unwrap_or_default();
    if s.samples == 0 {
        return format!("{name} ({a}) : connecté, pas d'audio mesuré (synchronisation ou silence)");
    }
    format!(
        "{name} ({a})\n  Latence totale : {} ms (min {}, max {}, p99 {})\n  = capture Windows {} + mise en paquet {} + réseau {} + tampon de gigue {} + Android/USB {}\n  Gigue réseau {} ms, marge {} ms\n  Paquets reçus {}, perdus {}, en retard {}",
        ms(s.latency_avg_us + s.capture_us),
        ms(s.latency_min_us + s.capture_us),
        ms(s.latency_max_us + s.capture_us),
        ms(s.latency_p99_us + s.capture_us),
        ms(s.capture_us),
        ms(s.packetize_us),
        ms(s.network_us),
        ms(s.jitter_buffer_us),
        ms(s.alsa_buffer_us),
        ms(s.jitter_us),
        ms(s.target_margin_us),
        s.packets_received,
        s.packets_lost,
        s.packets_late
    )
}

// ---------------------------------------------------------------------------
// Engine: sockets, network thread, beacon/housekeeping thread.

pub struct Engine {
    pub shared: Arc<Shared>,
    /// Taken by the stream controller (or the simulator).
    pub renderer: Option<Box<Renderer>>,
    threads: Vec<JoinHandle<()>>,
}

impl Engine {
    pub fn start(config: Config) -> std::io::Result<Engine> {
        let _ = now_us();
        let shared = Arc::new(Shared::new(config.clone()));
        *LOG_SINK.lock().unwrap() = Some(shared.clone());
        let sock = UdpSocket::bind(("0.0.0.0", config.port))?;
        set_socket_options(&sock);
        let (prod, cons) = spsc::channel(256);
        let (tx, rx) = mpsc::channel::<NetEvent>();
        log(&format!(
            "AudioRelay {} à l'écoute sur UDP {} (paquets de {} µs)",
            audiorelay_core::version_string(),
            config.port,
            config.packet_us
        ));
        if config.key.is_none() {
            log("Aucun mot de passe : les PC seront refusés");
        }
        let mut threads = Vec::new();
        {
            let sock = sock.try_clone()?;
            let sh = shared.clone();
            let ns = NetSettings {
                key: config.key,
                name: config.name.clone(),
                frames_per_packet: config.frames_per_packet() as u16,
            };
            threads.push(
                std::thread::Builder::new()
                    .name("ar-net".into())
                    .spawn(move || {
                        raise_priority();
                        server::net_thread(sock, ns, &sh.net, prod, tx, now_us, log)
                    })?,
            );
        }
        {
            let sh = shared.clone();
            threads.push(
                std::thread::Builder::new()
                    .name("ar-beacon".into())
                    .spawn(move || beacon_loop(sh))?,
            );
        }
        let renderer = Renderer::new(shared.clone(), sock, cons, rx);
        Ok(Engine {
            shared,
            renderer: Some(Box::new(renderer)),
            threads,
        })
    }

    /// Stops the worker threads. The audio streams must be closed first.
    pub fn stop(mut self) {
        self.shared.net.stop.store(true, Ordering::Relaxed);
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
        *LOG_SINK.lock().unwrap() = None;
    }

    pub fn status_text(&self) -> String {
        status_text(&self.shared)
    }
}

fn set_socket_options(sock: &UdpSocket) {
    use std::os::fd::AsRawFd;
    let tos: libc::c_int = proto::DSCP_EF_TOS as libc::c_int;
    let prio: libc::c_int = 6;
    unsafe {
        libc::setsockopt(
            sock.as_raw_fd(),
            libc::IPPROTO_IP,
            libc::IP_TOS,
            &tos as *const _ as *const libc::c_void,
            4,
        );
        libc::setsockopt(
            sock.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PRIORITY,
            &prio as *const _ as *const libc::c_void,
            4,
        );
    }
}

/// Android's THREAD_PRIORITY_URGENT_AUDIO (nice -19), allowed for apps.
pub fn raise_priority() {
    unsafe {
        libc::setpriority(libc::PRIO_PROCESS, 0, -19);
    }
}

fn beacon_loop(shared: Arc<Shared>) {
    let Ok(sock) = UdpSocket::bind(("0.0.0.0", 0)) else {
        return;
    };
    sock.set_broadcast(true).ok();
    let mut buf = [0u8; 300];
    let n = proto::write_beacon(&mut buf, shared.config.port, &shared.config.name);
    let mut cpu = ProcessCpu::default();
    let mut tick = 0u32;
    while !shared.net.stop.load(Ordering::Relaxed) {
        if tick % 5 == 0 {
            let _ = sock.send_to(&buf[..n], ("255.255.255.255", proto::BEACON_PORT));
        }
        if tick % 10 == 0 {
            shared.cpu_permille.store(cpu.sample(), Ordering::Relaxed);
        }
        tick = tick.wrapping_add(1);
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// CPU used by this process, per mille of one core (/proc/self/stat; the
/// system-wide /proc/stat is not readable by apps).
#[derive(Default)]
struct ProcessCpu {
    last_ticks: u64,
    last_ns: u64,
}

impl ProcessCpu {
    fn sample(&mut self) -> u16 {
        let Ok(s) = std::fs::read_to_string("/proc/self/stat") else {
            return 0;
        };
        let Some(rest) = s.rfind(')').map(|i| &s[i + 2..]) else {
            return 0;
        };
        let f: Vec<&str> = rest.split_whitespace().collect();
        // Fields after the command: state is index 0, utime 11, stime 12.
        let ticks = f.get(11).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0)
            + f.get(12).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
        let now = now_ns();
        let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as u64;
        let r = if self.last_ns > 0 && now > self.last_ns {
            let used_ns = (ticks - self.last_ticks.min(ticks)) * 1_000_000_000 / hz;
            (used_ns * 1000 / (now - self.last_ns)).min(65535) as u16
        } else {
            0
        };
        self.last_ticks = ticks;
        self.last_ns = now;
        r
    }
}

pub fn status_text(shared: &Shared) -> String {
    let mut s = String::new();
    let lat = shared.latency_us.load(Ordering::Relaxed);
    let n = shared.clients.load(Ordering::Relaxed);
    s.push_str(&format!(
        "AudioRelay {} (protocole {})\n",
        audiorelay_core::version_string(),
        proto::PROTOCOL_VERSION
    ));
    s.push_str(&format!(
        "Nom réseau : {} (UDP {})\n",
        shared.config.name, shared.config.port
    ));
    s.push_str(&format!(
        "Mot de passe : {}\n",
        if shared.config.key.is_some() {
            "configuré"
        } else {
            "AUCUN"
        }
    ));
    if let Ok(i) = shared.streams.lock() {
        if i.output.is_empty() {
            s.push_str("Sortie : aucune\n");
        } else {
            s.push_str(&format!("Sortie : {}\n  {}\n", i.output, i.output_detail));
        }
        if i.mic.is_empty() {
            s.push_str("Micro : aucun (branchez le dongle du casque)\n");
        } else {
            s.push_str(&format!("Micro : {}\n  {}\n", i.mic, i.mic_detail));
        }
        if !i.error.is_empty() {
            s.push_str(&format!("Erreur audio : {}\n", i.error));
        }
    }
    let a = shared.out_anchor_ns.load(Ordering::Relaxed) != NO_ANCHOR;
    s.push_str(&format!(
        "Mesure Android/USB : {}\n",
        if a {
            "horodatage AAudio (réel)"
        } else {
            "estimation (pas d'horodatage AAudio)"
        }
    ));
    s.push_str(&format!(
        "Coupures sortie : {}   débordements micro : {}\n",
        shared.underruns.load(Ordering::Relaxed),
        shared.mic_overruns.load(Ordering::Relaxed)
    ));
    s.push_str(&format!(
        "CPU de l'app : {:.1} %\n",
        shared.cpu_permille.load(Ordering::Relaxed) as f64 / 10.0
    ));
    let link = match shared.link.load(Ordering::Relaxed) {
        proto::LINK_WIFI => {
            let d = shared.wifi_dbm.load(Ordering::Relaxed);
            if d != 0 {
                format!("Wi-Fi, signal {d} dBm")
            } else {
                "Wi-Fi".into()
            }
        }
        proto::LINK_ETHERNET => "Ethernet".into(),
        _ => "inconnu".into(),
    };
    s.push_str(&format!("Réseau : {link}\n"));
    s.push_str(&format!("\nPC connectés : {n}"));
    if lat > 0 {
        s.push_str(&format!("   latence {} ms", ms(lat)));
    }
    s.push('\n');
    if let Ok(t) = shared.snapshot.lock() {
        if n > 0 {
            for c in &t.clients {
                s.push_str(&format!("• {c}\n"));
            }
        }
    }
    if let Ok(l) = shared.logs.lock() {
        if !l.is_empty() {
            s.push_str("\nJournal :\n");
            for line in l.iter() {
                s.push_str(line);
                s.push('\n');
            }
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stereo_to_device_layouts() {
        let st = [100i16, -100, 2000, 1000];
        let mut o = [0i16; 8];
        to_device(&st, 2, &mut o[..4]);
        assert_eq!(&o[..4], &st);
        to_device(&st, 1, &mut o[..2]);
        assert_eq!(&o[..2], &[0, 1500]);
        to_device(&st, 4, &mut o);
        assert_eq!(o, [100, -100, 0, 0, 2000, 1000, 0, 0]);
    }

    #[test]
    fn process_cpu_reads_proc() {
        let mut c = ProcessCpu::default();
        assert_eq!(c.sample(), 0);
        std::thread::sleep(Duration::from_millis(20));
        assert!(c.sample() <= 1000 * 64);
    }
}
