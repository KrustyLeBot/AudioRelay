//! `audiorelay fakepc`: a test client that behaves like the Windows app
//! (handshake, clock sync, 3-channel stream at real-time pace) and prints the
//! latency statistics the Pi sends back. Used for the local end-to-end test
//! and handy to check a Pi from any Linux machine.

use crate::server::now_us;
use audiorelay_core::auth;
use audiorelay_core::codec;
use audiorelay_core::client::{self, ClientConfig, Handler, Link, Restart, State};
use audiorelay_core::discovery::{self, Discovery};
use audiorelay_core::proto::{self, AudioHeader, Stats};
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub struct Options {
    pub server: Option<String>,
    pub password: String,
    pub seconds: u64,
    pub json: bool,
    /// Send compressed sound, as the Windows app does on a weak link.
    pub compressed: bool,
    /// Ask the receiver to restart after 2 s.
    pub restart: bool,
}

#[derive(Default)]
struct Collected {
    state: String,
    reports: Vec<Stats>,
    mic_packets: u64,
}

struct H(Arc<Mutex<Collected>>, bool, Option<Arc<Discovery>>, Arc<Link>);

impl Handler for H {
    fn on_mic(&mut self, _h: &AudioHeader, _p: &[u8], _a: u64) {
        self.0.lock().unwrap().mic_packets += 1;
    }
    fn on_stats(&mut self, s: Stats) {
        if !self.1 && s.samples > 0 {
            println!(
                "latence {:.2} ms (min {:.2}, max {:.2}, p99 {:.2}) = paquet {:.2} + réseau {:.2} + tampon {:.2} + sortie {:.2} | gigue {:.2} ms | perdus {} en retard {}",
                s.latency_avg_us as f64 / 1000.0,
                s.latency_min_us as f64 / 1000.0,
                s.latency_max_us as f64 / 1000.0,
                s.latency_p99_us as f64 / 1000.0,
                s.packetize_us as f64 / 1000.0,
                s.network_us as f64 / 1000.0,
                s.jitter_buffer_us as f64 / 1000.0,
                s.alsa_buffer_us as f64 / 1000.0,
                s.jitter_us as f64 / 1000.0,
                s.packets_lost,
                s.packets_late
            );
        }
        if let Some(f) = self.2.as_ref().and_then(|d| d.leave_for(!s.headset.is_empty())) {
            println!("MOVE {}", f.name);
            self.3.reconnect.store(true, Ordering::Relaxed);
        }
        self.0.lock().unwrap().reports.push(s);
    }
    fn on_state(&mut self, s: &State) {
        if !self.1 {
            println!("[{}]", s.label());
        }
        self.0.lock().unwrap().state = format!("{s:?}");
    }
    fn on_restart(&mut self, r: Restart) {
        println!("RESTART {r:?}");
    }
}

pub fn run(o: Options) -> std::io::Result<()> {
    let _ = now_us();
    let manual: Option<SocketAddr> = o.server.as_deref().and_then(discovery::parse_manual);
    let sock = UdpSocket::bind(("0.0.0.0", 0))?;
    crate::server::set_dscp(&sock);
    let link = Link::new(sock.try_clone()?, Some(auth::derive_key(&o.password)));
    let stop = Arc::new(AtomicBool::new(false));
    let data = Arc::new(Mutex::new(Collected::default()));

    // Sender: a 440 Hz tone on Game, 660 Hz on Chat, at real-time pace.
    let sender = {
        let link = link.clone();
        let stop = stop.clone();
        let compressed = o.compressed;
        std::thread::spawn(move || {
            crate::server::set_realtime(60);
            let mut buf = [0u8; proto::MAX_PACKET];
            let mut samples = vec![0i16; 5000 * 3];
            let mut seq = 0u32;
            let mut phase = 0u64;
            let mut next = now_us();
            let mut enc = codec::Encoder::new(proto::SAMPLE_RATE, 2, codec::GAME_BITRATE).zip(codec::Encoder::new(proto::SAMPLE_RATE, 1, codec::CHAT_BITRATE));
            let mut coded = [0u8; 1200];
            while !stop.load(Ordering::Relaxed) {
                let fpp = link.frames_per_packet();
                if fpp == 0 {
                    std::thread::sleep(Duration::from_millis(20));
                    next = now_us();
                    continue;
                }
                // Compressed: 10 ms at once, numbered in packets of `fpp`.
                let slots = if compressed && codec::MAX_FRAMES % fpp == 0 { codec::MAX_FRAMES / fpp } else { 1 };
                let slot = fpp;
                let fpp = fpp * slots;
                let dur = fpp as u64 * 1_000_000 / proto::SAMPLE_RATE as u64;
                // The packet's frames "exist" once its duration has elapsed.
                let capture_ts = next;
                next += dur;
                let now = now_us();
                if next > now {
                    std::thread::sleep(Duration::from_micros(next - now));
                }
                for f in 0..fpp {
                    let t = (phase + f as u64) as f64 / proto::SAMPLE_RATE as f64;
                    let g = (t * 440.0 * std::f64::consts::TAU).sin() * 8000.0;
                    let c = (t * 660.0 * std::f64::consts::TAU).sin() * 8000.0;
                    samples[3 * f] = g as i16;
                    samples[3 * f + 1] = g as i16;
                    samples[3 * f + 2] = c as i16;
                }
                phase += fpp as u64;
                let send_offset = now_us().saturating_sub(capture_ts).min(i16::MAX as u64) as i16;
                let h = AudioHeader {
                    seq,
                    capture_ts,
                    send_offset_us: send_offset,
                    codec: proto::Codec::Pcm16 as u8,
                    channels: 3,
                    frames: fpp as u16,
                    sample_rate: proto::SAMPLE_RATE,
                };
                if let (true, Some((eg, ec))) = (slots > 1, enc.as_mut()) {
                    let game: Vec<i16> = (0..fpp).flat_map(|f| [samples[3 * f], samples[3 * f + 1]]).collect();
                    let chat: Vec<i16> = (0..fpp).map(|f| samples[3 * f + 2]).collect();
                    let end = eg.append(&game, &mut coded, 0).and_then(|at| ec.append(&chat, &mut coded, at)).unwrap_or(0);
                    let h = AudioHeader { codec: proto::Codec::Opus as u8, ..h };
                    link.send_audio_raw(&mut buf, &h, &coded[..end]);
                    seq = seq.wrapping_add((fpp / slot) as u32);
                } else if link.send_audio(&mut buf, &h, &samples[..fpp * 3]) {
                    seq = seq.wrapping_add(1);
                }
            }
        })
    };

    let net = {
        let link = link.clone();
        let stop = stop.clone();
        let disc = if manual.is_none() { Some(Arc::new(Discovery::start())) } else { None };
        let mut h = H(data.clone(), o.json, disc.clone(), link.clone());
        std::thread::spawn(move || {
            let cfg = ClientConfig { client_id: client::new_client_id(), name: "fakepc".into(), manual };
            client::run(
                link,
                cfg,
                |forget| {
                    let d = disc.as_ref()?;
                    if forget {
                        d.forget();
                    }
                    d.current().map(|f| f.addr)
                },
                &mut h,
                &stop,
                now_us,
            );
        })
    };

    let mut left = o.seconds;
    if o.restart {
        std::thread::sleep(Duration::from_secs(2));
        // Only what comes after the restart counts.
        data.lock().unwrap().reports.clear();
        link.restart.store(true, Ordering::Relaxed);
        left = left.saturating_sub(2);
    }
    std::thread::sleep(Duration::from_secs(left));
    stop.store(true, Ordering::Relaxed);
    let _ = sender.join();
    let _ = net.join();

    let d = data.lock().unwrap();
    // Skip the first two seconds (connection, clock sync, buffer settling).
    let steady: Vec<&Stats> = d.reports.iter().filter(|s| s.samples > 0).skip(4).collect();
    if steady.is_empty() {
        println!("RESULT ok=false state={} reports={}", d.state, d.reports.len());
        return Err(std::io::Error::other("no latency measured"));
    }
    let avg = steady.iter().map(|s| s.latency_avg_us as u64).sum::<u64>() / steady.len() as u64;
    let p99 = steady.iter().map(|s| s.latency_p99_us).max().unwrap_or(0);
    let max = steady.iter().map(|s| s.latency_max_us).max().unwrap_or(0);
    let min = steady.iter().map(|s| s.latency_min_us).min().unwrap_or(0);
    let last = steady.last().unwrap();
    println!(
        "RESULT ok=true avg_us={avg} min_us={min} max_us={max} p99_us={p99} margin_us={} packetize_us={} network_us={} jitter_buffer_us={} output_us={} lost={} late={} received={} mic_packets={}",
        last.target_margin_us, last.packetize_us, last.network_us, last.jitter_buffer_us, last.alsa_buffer_us, last.packets_lost, last.packets_late, last.packets_received, d.mic_packets
    );
    Ok(())
}
