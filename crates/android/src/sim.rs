//! `audiorelay-android-sim`: runs the Android engine on a PC with a timer in
//! place of the AAudio callback (no sound device), so that the end-to-end
//! test can measure it with `audiorelay fakepc` exactly like the Pi.
//!
//! Usage: AUDIORELAY_PASSWORD=secret audiorelay-android-sim [--port N] [--burst FRAMES] [--headset]

use audiorelay::engine::{log, now_us, Config, Engine, OutputLatency};
use audiorelay_core::{auth, proto};
use std::time::Duration;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let arg = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).and_then(|v| v.parse::<u32>().ok());
    let port = arg("--port").unwrap_or(proto::DEFAULT_PORT as u32) as u16;
    // A typical AAudio low-latency burst at 48 kHz (2 ms), two of them queued.
    let burst = arg("--burst").unwrap_or(96) as usize;
    let password = std::env::var("AUDIORELAY_PASSWORD").unwrap_or_default();
    let config = Config {
        key: (!password.is_empty()).then(|| auth::derive_key(&password)),
        name: "audiorelay-android-sim".into(),
        port,
        packet_us: 2500,
        jitter_min_us: 1000,
        coverage_permille: 990,
    };
    let mut engine = match Engine::start(config) {
        Ok(e) => e,
        Err(e) => {
            log(&format!("cannot start: {e}"));
            std::process::exit(1);
        }
    };
    let mut r = engine.renderer.take().unwrap();
    r.output_started(proto::SAMPLE_RATE);
    if args.iter().any(|a| a == "--headset") {
        r.headset_label = "Simulated headset".into();
        engine.shared.headset.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    let mut out = vec![0i16; burst * 2];
    let step = burst as u64 * 1_000_000 / proto::SAMPLE_RATE as u64;
    let queued_us = (2 * step) as u32;
    let mut next = now_us();
    let mut last_status = now_us();
    loop {
        next += step;
        let now = now_us();
        if next > now {
            std::thread::sleep(Duration::from_micros(next - now));
        } else if now - next > 50_000 {
            next = now;
        }
        r.render(&mut out, 2, burst, OutputLatency::Fixed(queued_us), &mut |_| 0);
        if now - last_status > 5_000_000 {
            last_status = now;
            eprintln!("{}", engine.status_text());
        }
    }
}
