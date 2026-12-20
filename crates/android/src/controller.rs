//! Opens and supervises the AAudio streams: output (data callback drives
//! the renderer) and microphone input (read without blocking inside that
//! same callback, the usual full-duplex pattern). Reopens them when the
//! headset is plugged / unplugged, grows the output buffer after underruns
//! and keeps the timestamp anchors used to measure the Android audio delay.

use crate::aaudio::{self, AAudioStream};
use crate::engine::{log, now_ns, OutputLatency, Renderer, Shared, MAX_FRAMES, NO_ANCHOR};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Audio devices chosen by the Java side (0 = default output / no mic).
#[derive(Clone, Default)]
pub struct Devices {
    pub out_id: i32,
    pub in_id: i32,
    pub out_name: String,
    pub in_name: String,
}

pub static DEVICES: Mutex<Option<Devices>> = Mutex::new(None);
pub static DEVICES_GEN: AtomicU64 = AtomicU64::new(0);

pub fn set_devices(d: Devices) {
    *DEVICES.lock().unwrap() = Some(d);
    DEVICES_GEN.fetch_add(1, Ordering::AcqRel);
}

struct CbCtx {
    renderer: Box<Renderer>,
    input: *mut AAudioStream,
    in_ch: usize,
    in_float: bool,
    out_ch: usize,
    out_float: bool,
    tmp: Vec<i16>,
    in_f32: Vec<f32>,
    lost: AtomicBool,
}

unsafe extern "C" fn data_cb(
    _s: *mut AAudioStream,
    user: *mut c_void,
    data: *mut c_void,
    n: i32,
) -> i32 {
    let ctx = &mut *(user as *mut CbCtx);
    let CbCtx {
        renderer,
        input,
        in_ch,
        in_float,
        out_ch,
        out_float,
        tmp,
        in_f32,
        lost,
    } = ctx;
    let (input, in_ch, in_float, out_ch) = (*input, *in_ch, *in_float, *out_ch);
    let total = n.max(0) as usize;
    let mut done = 0usize;
    while done < total {
        let k = (total - done).min(MAX_FRAMES);
        let mut mic = |buf: &mut [i16]| -> i64 {
            if input.is_null() || in_ch == 0 {
                return 0;
            }
            let frames = (buf.len() / in_ch).min(in_f32.len() / in_ch);
            let r = if in_float {
                let r = aaudio::AAudioStream_read(
                    input,
                    in_f32.as_mut_ptr() as *mut c_void,
                    frames as i32,
                    0,
                );
                if r > 0 {
                    for i in 0..r as usize * in_ch {
                        buf[i] = (in_f32[i] * 32767.0).clamp(-32768.0, 32767.0) as i16;
                    }
                }
                r
            } else {
                aaudio::AAudioStream_read(input, buf.as_mut_ptr() as *mut c_void, frames as i32, 0)
            };
            if r < 0 {
                lost.store(true, Ordering::Relaxed);
                return 0;
            }
            r as i64
        };
        if *out_float {
            renderer.render(
                &mut tmp[..k * out_ch],
                out_ch,
                k,
                OutputLatency::Stream,
                &mut mic,
            );
            let dst =
                std::slice::from_raw_parts_mut((data as *mut f32).add(done * out_ch), k * out_ch);
            for (d, s) in dst.iter_mut().zip(tmp.iter()) {
                *d = *s as f32 / 32768.0;
            }
        } else {
            let dst =
                std::slice::from_raw_parts_mut((data as *mut i16).add(done * out_ch), k * out_ch);
            renderer.render(dst, out_ch, k, OutputLatency::Stream, &mut mic);
        }
        done += k;
    }
    aaudio::CALLBACK_RESULT_CONTINUE
}

unsafe extern "C" fn error_cb(_s: *mut AAudioStream, user: *mut c_void, _error: i32) {
    // Called on its own thread; the controller reopens the streams.
    let ctx = &*(user as *const CbCtx);
    ctx.lost.store(true, Ordering::Relaxed);
}

pub struct Controller {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Controller {
    pub fn start(shared: Arc<Shared>, renderer: Box<Renderer>) -> Controller {
        let stop = Arc::new(AtomicBool::new(false));
        let st = stop.clone();
        let thread = std::thread::Builder::new()
            .name("ar-streams".into())
            .spawn(move || run(shared, renderer, st))
            .ok();
        Controller { stop, thread }
    }

    pub fn stop(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

struct Streams {
    out: *mut AAudioStream,
    input: *mut AAudioStream,
    out_rate: i32,
    in_rate: i32,
    burst: i32,
    xruns_base: u32,
    last_xruns: i32,
    in_xruns: i32,
}

fn run(shared: Arc<Shared>, renderer: Box<Renderer>, stop: Arc<AtomicBool>) {
    let mut ctx = Box::new(CbCtx {
        renderer,
        input: std::ptr::null_mut(),
        in_ch: 0,
        in_float: false,
        out_ch: 2,
        out_float: false,
        tmp: vec![0; MAX_FRAMES * 8],
        in_f32: vec![0.0; MAX_FRAMES * 2],
        lost: AtomicBool::new(false),
    });
    let ctx_ptr: *mut CbCtx = &mut *ctx;
    let mut st = Streams {
        out: std::ptr::null_mut(),
        input: std::ptr::null_mut(),
        out_rate: 48000,
        in_rate: 48000,
        burst: 0,
        xruns_base: 0,
        last_xruns: 0,
        in_xruns: 0,
    };
    let mut opened_gen = u64::MAX;
    let mut retry_at = Instant::now();
    let mut last_ts = Instant::now();

    while !stop.load(Ordering::Relaxed) {
        let gen = DEVICES_GEN.load(Ordering::Acquire);
        let lost = ctx.lost.load(Ordering::Relaxed);
        if gen != opened_gen || lost || (st.out.is_null() && Instant::now() >= retry_at) {
            if lost {
                log("Flux audio interrompu (casque débranché ?), réouverture");
            }
            close_all(&mut st, &shared);
            // No stream is running: the context is ours again.
            let c = unsafe { &mut *ctx_ptr };
            c.input = std::ptr::null_mut();
            c.lost.store(false, Ordering::Relaxed);
            let dev = DEVICES.lock().unwrap().clone().unwrap_or_default();
            opened_gen = gen;
            if let Err(e) = open_all(&mut st, c, ctx_ptr, &dev, &shared) {
                log(&format!("Ouverture audio impossible : {e}"));
                shared.streams.lock().unwrap().error = e;
                close_all(&mut st, &shared);
                retry_at = Instant::now() + Duration::from_secs(2);
            }
        }
        if !st.out.is_null() && last_ts.elapsed() >= Duration::from_millis(100) {
            last_ts = Instant::now();
            supervise(&mut st, &shared);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    close_all(&mut st, &shared);
}

fn close_all(st: &mut Streams, shared: &Shared) {
    if !st.out.is_null() {
        st.xruns_base += st.last_xruns.max(0) as u32;
        st.last_xruns = 0;
    }
    aaudio::close(&mut st.out);
    aaudio::close(&mut st.input);
    shared.out_anchor_ns.store(NO_ANCHOR, Ordering::Relaxed);
    shared.in_anchor_ns.store(NO_ANCHOR, Ordering::Relaxed);
    let mut i = shared.streams.lock().unwrap();
    i.output.clear();
    i.output_detail.clear();
    i.mic.clear();
    i.mic_detail.clear();
}

fn open_all(
    st: &mut Streams,
    c: &mut CbCtx,
    ctx_ptr: *mut CbCtx,
    dev: &Devices,
    shared: &Shared,
) -> Result<(), String> {
    // Microphone first, so that it is running when the output callback reads it.
    c.in_ch = 0;
    if dev.in_id > 0 {
        let req = aaudio::Request {
            direction: aaudio::DIRECTION_INPUT,
            device_id: dev.in_id,
            channels: 1,
            data_cb: None,
            error_cb: Some(error_cb),
            user: ctx_ptr as *mut c_void,
        };
        match aaudio::open(&req) {
            Ok(s) => unsafe {
                let ch = aaudio::AAudioStream_getChannelCount(s).clamp(1, 2) as usize;
                st.in_rate = aaudio::AAudioStream_getSampleRate(s);
                c.in_float = aaudio::AAudioStream_getFormat(s) == aaudio::FORMAT_PCM_FLOAT;
                let r = aaudio::AAudioStream_requestStart(s);
                if r != aaudio::OK {
                    let mut s = s;
                    aaudio::close(&mut s);
                    log(&format!(
                        "Micro : démarrage impossible ({})",
                        aaudio::result_text(r)
                    ));
                } else {
                    st.input = s;
                    st.in_xruns = 0;
                    c.input = s;
                    c.in_ch = ch;
                    let mut i = shared.streams.lock().unwrap();
                    i.mic = dev.in_name.clone();
                    i.mic_detail = aaudio::describe(s);
                }
            },
            Err(e) => log(&format!(
                "Micro {} : ouverture impossible ({e})",
                dev.in_name
            )),
        }
    }
    c.renderer.mic_started(st.in_rate.max(8000) as u32, c.in_ch);

    let req = aaudio::Request {
        direction: aaudio::DIRECTION_OUTPUT,
        device_id: dev.out_id,
        channels: 2,
        data_cb: Some(data_cb),
        error_cb: Some(error_cb),
        user: ctx_ptr as *mut c_void,
    };
    let s = aaudio::open(&req)?;
    st.out = s;
    unsafe {
        st.out_rate = aaudio::AAudioStream_getSampleRate(s);
        if st.out_rate != 48000 {
            return Err(format!(
                "la sortie impose {} Hz au lieu de 48000 Hz",
                st.out_rate
            ));
        }
        let ch = aaudio::AAudioStream_getChannelCount(s);
        if !(1..=8).contains(&ch) {
            return Err(format!("nombre de canaux inattendu : {ch}"));
        }
        c.out_ch = ch as usize;
        c.out_float = aaudio::AAudioStream_getFormat(s) == aaudio::FORMAT_PCM_FLOAT;
        st.burst = aaudio::AAudioStream_getFramesPerBurst(s).max(16);
        // One burst in exclusive (MMAP) mode, two otherwise; grown by one
        // burst after each underrun.
        let mmap = aaudio::AAudioStream_getSharingMode(s) == aaudio::SHARING_MODE_EXCLUSIVE;
        aaudio::AAudioStream_setBufferSizeInFrames(s, st.burst * if mmap { 1 } else { 2 });
        st.last_xruns = 0;
        set_fallback(st, shared);
        c.renderer.output_started(st.out_rate as u32);
        c.renderer.headset_label = if dev.out_id > 0 {
            dev.out_name.clone()
        } else {
            String::new()
        };
        c.renderer.route_label = format!(
            "Android, Game + Chat mélangés, {} canal(aux), rafale {:.1} ms, {}",
            ch,
            st.burst as f64 * 1000.0 / st.out_rate as f64,
            if aaudio::AAudioStream_getSharingMode(s) == aaudio::SHARING_MODE_EXCLUSIVE {
                "exclusif MMAP"
            } else {
                "partagé"
            }
        );
        let r = aaudio::AAudioStream_requestStart(s);
        if r != aaudio::OK {
            return Err(format!(
                "démarrage de la sortie : {}",
                aaudio::result_text(r)
            ));
        }
    }
    let mut i = shared.streams.lock().unwrap();
    i.output = if dev.out_name.is_empty() {
        "sortie par défaut du téléphone".into()
    } else {
        dev.out_name.clone()
    };
    i.output_detail = aaudio::describe(s);
    i.error.clear();
    log(&format!(
        "Sortie ouverte : {} ({})",
        i.output, i.output_detail
    ));
    if !i.mic.is_empty() {
        log(&format!("Micro ouvert : {} ({})", i.mic, i.mic_detail));
    }
    Ok(())
}

/// Latency estimate while AAudio gives no timestamp: the queued buffer.
fn set_fallback(st: &Streams, shared: &Shared) {
    let size = unsafe { aaudio::AAudioStream_getBufferSizeInFrames(st.out) }.max(0) as u64;
    shared.out_fallback_us.store(
        (size * 1_000_000 / st.out_rate.max(1) as u64) as u32,
        Ordering::Relaxed,
    );
}

fn supervise(st: &mut Streams, shared: &Shared) {
    unsafe {
        // Timestamp anchors: time at which frame 0 is (would be) presented /
        // was captured, so the callback can date any frame index.
        if let Some((pos, t)) = aaudio::timestamp(st.out) {
            let a = t - (pos as i128 * 1_000_000_000 / st.out_rate.max(1) as i128) as i64;
            // Sanity check against the clock (a broken HAL can report nonsense).
            let now = now_ns() as i64;
            if (now - a).abs() < 3_600 * 1_000_000_000 {
                shared.out_anchor_ns.store(a, Ordering::Relaxed);
            }
        }
        if !st.input.is_null() {
            if let Some((pos, t)) = aaudio::timestamp(st.input) {
                let a = t - (pos as i128 * 1_000_000_000 / st.in_rate.max(1) as i128) as i64;
                shared.in_anchor_ns.store(a, Ordering::Relaxed);
            }
            let x = aaudio::AAudioStream_getXRunCount(st.input);
            if x > st.in_xruns {
                shared
                    .mic_overruns
                    .fetch_add((x - st.in_xruns) as u32, Ordering::Relaxed);
                st.in_xruns = x;
            }
        }
        // Underruns: count them and add one burst of buffer each time.
        let x = aaudio::AAudioStream_getXRunCount(st.out);
        if x > st.last_xruns {
            st.last_xruns = x;
            shared
                .underruns
                .store(st.xruns_base + x as u32, Ordering::Relaxed);
            let size = aaudio::AAudioStream_getBufferSizeInFrames(st.out);
            let cap = aaudio::AAudioStream_getBufferCapacityInFrames(st.out);
            if size + st.burst <= cap && size < st.burst * 8 {
                let n = aaudio::AAudioStream_setBufferSizeInFrames(st.out, size + st.burst);
                log(&format!(
                    "Coupure de la sortie : tampon agrandi à {n} trames ({:.1} ms)",
                    n as f64 * 1000.0 / st.out_rate as f64
                ));
                set_fallback(st, shared);
                if let Ok(mut i) = shared.streams.lock() {
                    i.output_detail = aaudio::describe(st.out);
                }
            }
        }
    }
}
