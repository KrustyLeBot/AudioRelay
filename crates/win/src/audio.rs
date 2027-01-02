//! WASAPI capture of Game/Chat (loopback) and microphone playback.

use crate::devices;
use crate::util::{log, now_us, wide};
use audiorelay_core::client::Link;
use audiorelay_core::codec;
use audiorelay_core::jitter::{JitterBuffer, JitterConfig, PacketMeta};
use audiorelay_core::proto::{self, AudioHeader};
use audiorelay_core::spsc;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Media::Audio::*;
use windows::Win32::Media::KernelStreaming::WAVE_FORMAT_EXTENSIBLE;
use windows::Win32::Media::Multimedia::{KSDATAFORMAT_SUBTYPE_IEEE_FLOAT, WAVE_FORMAT_IEEE_FLOAT};
use windows::Win32::System::Com::{CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED};
use windows::Win32::System::Threading::{AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, CreateEventW, WaitForMultipleObjects};

pub(crate) const RATE: u32 = proto::SAMPLE_RATE;
/// Windows mixer → loopback capture (µs).
const CAPTURE_US: u32 = 100;

/// What the audio threads report to the UI.
#[derive(Default, Clone)]
pub struct AudioStatus {
    pub game: String,
    pub chat: String,
    pub mic: String,
    /// Windows engine period on the Game endpoint (µs).
    pub engine_period_us: u32,
    pub low_latency: bool,
    pub capture_error: Option<String>,
    pub mic_error: Option<String>,
    pub packets_sent: u64,
    pub mic_fill_us: u32,
    /// Average size of the blocks Windows hands to the loopback capture (µs).
    pub capture_chunk_us: u32,
    /// Microphone: receiver capture → ready to play in the virtual mic (µs).
    pub mic_latency_us: u32,
    /// Microphone jitter buffer ran dry (crackles).
    pub mic_underruns: u32,
    /// Local mode: headset name ("" when off).
    pub local_headset: String,
    /// Local mode: capture → plays in the headset (µs).
    pub local_latency_us: u32,
    pub local_underruns: u32,
    /// Packets the local mode received from the capture thread.
    pub local_packets: u32,
    pub local_error: Option<String>,
    /// Polling loops' wake-up interval (mean, max) in µs.
    pub local_wake_us: (u32, u32),
    pub capture_wake_us: (u32, u32),
    /// Peak level of what was captured during the last second
    /// (Game left, Game right, Chat), 0..32767.
    pub capture_peak: (u16, u16, u16),
    /// Same for what the local mode wrote to the headset.
    pub local_peak: (u16, u16, u16),
    /// Which capture path is used for Game/Chat, for the stats.
    pub capture_path: String,
    /// Which virtual cables are used ("Virtual Audio Cable, 3 lignes").
    pub cables: String,
}

pub struct Shared {
    pub link: Arc<Link>,
    pub stop: AtomicBool,
    pub status: Mutex<AudioStatus>,
    pub mic_rate: AtomicU32,
    /// Local mode allowed (tray menu, saved in config.ini).
    pub local_enabled: AtomicBool,
    /// Local mode running: the headset is on this PC, audio skips the network.
    pub local_active: AtomicBool,
    /// Comma-separated words that identify the headset ("arctis").
    pub local_filter: Mutex<String>,
    /// Experimental second capture path on the cables' recording side
    /// (`cable_capture = 1`). Off: on VB-Cable, opening that side in
    /// exclusive mode silences the cable for the apps playing into it.
    pub cable_capture: AtomicBool,
    /// Run the Game/Chat cables at the smallest engine period
    /// (`low_latency_cables`, on by default; see open_keepalive).
    pub low_latency_cables: AtomicBool,
    /// Bumped when the devices change or on « Reconfigurer »: the audio
    /// threads pick their endpoints again.
    pub device_gen: AtomicU32,
    /// Windows is going to sleep (or just woke up): every audio device is
    /// closed. An exclusive stream left open across sleep can hang in the
    /// USB audio driver on wake, and the process then cannot even be killed.
    pub suspended: AtomicBool,
    /// Time of the last wake-up (`now_us`, 0 = none since the start).
    pub woke_at: AtomicU64,
}

/// Waits while Windows sleeps. Call with every device closed.
pub(crate) fn wait_while_suspended(sh: &Shared) {
    while sh.suspended.load(Ordering::Relaxed) && !sh.stop.load(Ordering::Relaxed) {
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

pub(crate) struct ComGuard;
impl ComGuard {
    pub(crate) fn new() -> ComGuard {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }
        ComGuard
    }
}
impl Drop for ComGuard {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

pub(crate) struct Mmcss(HANDLE);
impl Mmcss {
    pub(crate) fn pro_audio() -> Option<Mmcss> {
        let mut idx = 0u32;
        let name = wide("Pro Audio");
        unsafe { AvSetMmThreadCharacteristicsW(PCWSTR(name.as_ptr()), &mut idx).ok().map(Mmcss) }
    }
}
impl Drop for Mmcss {
    fn drop(&mut self) {
        unsafe {
            let _ = AvRevertMmThreadCharacteristics(self.0);
        }
    }
}

/// Wakes a polling loop every millisecond. Windows 11 ignores
/// timeBeginPeriod(1) for a process with no visible window (a tray app):
/// a plain 1 ms timeout then sleeps ~15.6 ms. A high-resolution waitable
/// timer keeps 1 ms; without one, fall back to the timeout.
pub(crate) struct Ticker {
    timer: Option<HANDLE>,
    handles: Vec<HANDLE>,
}
impl Ticker {
    pub(crate) fn new() -> Ticker {
        use windows::Win32::System::Threading::{CreateWaitableTimerExW, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS};
        let timer = unsafe { CreateWaitableTimerExW(None, PCWSTR::null(), CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS.0) }.ok();
        if timer.is_none() {
            log("High-resolution timer unavailable; polling with 1 ms timeouts");
        }
        Ticker { timer, handles: Vec::with_capacity(8) }
    }

    /// Waits about 1 ms, or less when one of `events` fires.
    pub(crate) fn wait(&mut self, events: &[HANDLE]) {
        use windows::Win32::System::Threading::SetWaitableTimer;
        unsafe {
            if let Some(t) = self.timer {
                let due: i64 = -10_000; // 1 ms, relative, in 100 ns units
                if SetWaitableTimer(t, &due, 0, None, None, false).is_ok() {
                    self.handles.clear();
                    self.handles.extend_from_slice(events);
                    self.handles.push(t);
                    // The timeout only matters if the timer fails to fire.
                    let _ = WaitForMultipleObjects(&self.handles, false, 3);
                    return;
                }
            }
            if events.is_empty() {
                std::thread::sleep(Duration::from_millis(1));
            } else {
                let _ = WaitForMultipleObjects(events, false, 1);
            }
        }
    }
}
impl Drop for Ticker {
    fn drop(&mut self) {
        if let Some(t) = self.timer {
            unsafe {
                let _ = CloseHandle(t);
            }
        }
    }
}

/// Measures how late a polling loop wakes up (µs).
#[derive(Default)]
pub(crate) struct WakeStats {
    last: u64,
    max_us: u64,
    sum_us: u64,
    n: u64,
}
impl WakeStats {
    /// Records one wake-up; returns the time since the previous one.
    pub(crate) fn tick(&mut self, now: u64) -> u64 {
        let d = if self.last == 0 { 0 } else { now.saturating_sub(self.last) };
        self.last = now;
        if d > 0 && d < 1_000_000 {
            self.max_us = self.max_us.max(d);
            self.sum_us += d;
            self.n += 1;
        }
        d
    }
    /// (mean, max) since the last call, then starts over.
    pub(crate) fn take(&mut self) -> (u64, u64) {
        let r = (if self.n > 0 { self.sum_us / self.n } else { 0 }, self.max_us);
        self.max_us = 0;
        self.sum_us = 0;
        self.n = 0;
        r
    }
}

pub(crate) struct Event(pub(crate) HANDLE);
impl Event {
    pub(crate) fn new() -> windows::core::Result<Event> {
        unsafe { CreateEventW(None, false, false, PCWSTR::null()).map(Event) }
    }
}
impl Drop for Event {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

pub(crate) fn pcm16(channels: u16, rate: u32) -> WAVEFORMATEX {
    WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_PCM as u16,
        nChannels: channels,
        nSamplesPerSec: rate,
        nAvgBytesPerSec: rate * channels as u32 * 2,
        nBlockAlign: channels * 2,
        wBitsPerSample: 16,
        cbSize: 0,
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum SampleKind {
    I16,
    F32,
    I32,
    I24,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Fmt {
    pub(crate) kind: SampleKind,
    pub(crate) channels: usize,
    pub(crate) rate: u32,
    pub(crate) block: usize,
}

pub(crate) unsafe fn describe(f: *const WAVEFORMATEX) -> Fmt {
    let w = &*f;
    let mut tag = w.wFormatTag as u32;
    let mut float = tag == WAVE_FORMAT_IEEE_FLOAT;
    if tag == WAVE_FORMAT_EXTENSIBLE {
        let ext = &*(f as *const WAVEFORMATEXTENSIBLE);
        let sub = ext.SubFormat;
        float = sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT;
        tag = if float { WAVE_FORMAT_IEEE_FLOAT } else { WAVE_FORMAT_PCM };
    }
    let _ = tag;
    let kind = match (float, w.wBitsPerSample) {
        (true, _) => SampleKind::F32,
        (false, 16) => SampleKind::I16,
        (false, 24) => SampleKind::I24,
        _ => SampleKind::I32,
    };
    Fmt { kind, channels: w.nChannels as usize, rate: w.nSamplesPerSec, block: w.nBlockAlign as usize }
}

/// The Windows mixer works in float and loud games go past 1.0: bend the
/// top 10 % smoothly instead of clipping hard (harsh distortion).
#[inline]
fn soft_clip(v: f32) -> f32 {
    let a = v.abs();
    if a <= 0.9 {
        v
    } else {
        let x = (a - 0.9) / 0.1;
        // x / (1 + x) rises from 0 to 1: output stays below 1.0.
        (0.9 + 0.1 * x / (1.0 + x)).copysign(v)
    }
}

/// Reads frame `f`, channel `c` (clamped to the available channels) as i16.
#[inline]
pub(crate) unsafe fn sample(data: *const u8, fmt: &Fmt, f: usize, c: usize) -> i16 {
    let c = c.min(fmt.channels - 1);
    let p = data.add(f * fmt.block);
    match fmt.kind {
        SampleKind::I16 => *(p as *const i16).add(c),
        SampleKind::F32 => (soft_clip(*(p as *const f32).add(c)) * 32767.0) as i16,
        SampleKind::I32 => (*(p as *const i32).add(c) >> 16) as i16,
        SampleKind::I24 => {
            let b = p.add(c * 3);
            i16::from_le_bytes([*b.add(1), *b.add(2)])
        }
    }
}

// ---------------------------------------------------------------------------
// Capture side.

struct Loopback {
    client: IAudioClient,
    capture: IAudioCaptureClient,
    event: Event,
    fmt: Fmt,
    /// Low-latency silent render stream that keeps the endpoint's engine
    /// running at its smallest period (and loopback flowing in silence).
    _keepalive: Option<IAudioClient>,
    /// Ordinary render stream fed with silence. The 10 ms loopback only
    /// delivers blocks while an ordinary stream plays on the endpoint (the
    /// low-latency keepalive never shows up in it): without this one, a
    /// line where nothing plays stops the packets, and Chat alone was
    /// never sent because Game paces them.
    silence: Option<Silence>,
    engine_period_us: u32,
    low_latency: bool,
}

struct Silence {
    client: IAudioClient,
    render: IAudioRenderClient,
    buffer_frames: u32,
}

impl Silence {
    unsafe fn open(dev: &IMMDevice) -> Option<Silence> {
        let client: IAudioClient = dev.Activate(CLSCTX_ALL, None).ok()?;
        let mix = client.GetMixFormat().ok()?;
        let r = client.Initialize(AUDCLNT_SHAREMODE_SHARED, 0, 0, 0, mix, None);
        CoTaskMemFree(Some(mix as *const _));
        r.ok()?;
        let render: IAudioRenderClient = client.GetService().ok()?;
        let buffer_frames = client.GetBufferSize().ok()?;
        let s = Silence { client, render, buffer_frames };
        s.feed();
        s.client.Start().ok()?;
        Some(s)
    }

    /// Tops the buffer up with silence.
    unsafe fn feed(&self) {
        let Ok(padding) = self.client.GetCurrentPadding() else { return };
        let free = self.buffer_frames.saturating_sub(padding);
        if free > 0 && self.render.GetBuffer(free).is_ok() {
            let _ = self.render.ReleaseBuffer(free, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32);
        }
    }
}

impl Loopback {
    unsafe fn feed_silence(&self) {
        if let Some(s) = &self.silence {
            s.feed();
        }
    }
}

unsafe fn open_keepalive(dev: &IMMDevice, low_latency: bool) -> (Option<IAudioClient>, u32, bool) {
    // IAudioClient3: ask the engine for its minimum period. All streams on
    // the endpoint, including the game's, then run at that period. Measured
    // on a real PC: ~20 ms less from the game to the loopback. VB-Cable goes
    // silent with it at a 3x256 cable latency (3x512 is fine);
    // low_latency_cables = 0 turns it off.
    if !low_latency {
    } else if let Ok(c3) = dev.Activate::<IAudioClient3>(CLSCTX_ALL, None) {
        if let Ok(mix) = c3.GetMixFormat() {
            let (mut def, mut fund, mut min, mut max) = (0u32, 0u32, 0u32, 0u32);
            let rate = (*mix).nSamplesPerSec.max(1);
            if c3.GetSharedModeEnginePeriod(mix, &mut def, &mut fund, &mut min, &mut max).is_ok() && min > 0 {
                if c3.InitializeSharedAudioStream(0, min, mix, None).is_ok() && c3.Start().is_ok() {
                    CoTaskMemFree(Some(mix as *const _));
                    let us = (min as u64 * 1_000_000 / rate as u64) as u32;
                    log(&format!("Low-latency engine period: {min} frames ({us} µs), default {def}"));
                    use windows::core::Interface;
                    return (c3.cast::<IAudioClient>().ok(), us, min < def);
                }
            }
            CoTaskMemFree(Some(mix as *const _));
        }
    }
    // Fallback: plain shared stream, default engine period.
    if let Ok(c) = dev.Activate::<IAudioClient>(CLSCTX_ALL, None) {
        let mut def = 0i64;
        let _ = c.GetDevicePeriod(Some(&mut def), None);
        if let Ok(mix) = c.GetMixFormat() {
            if c.Initialize(AUDCLNT_SHAREMODE_SHARED, 0, 0, 0, mix, None).is_ok() && c.Start().is_ok() {
                CoTaskMemFree(Some(mix as *const _));
                return (Some(c), (def / 10) as u32, false);
            }
            CoTaskMemFree(Some(mix as *const _));
        }
        return (None, (def / 10) as u32, false);
    }
    (None, 10_000, false)
}

unsafe fn open_loopback(id: &str, low_latency: bool) -> windows::core::Result<Loopback> {
    let dev = devices::device_by_id(id)?;
    let (keep, period_us, low) = open_keepalive(&dev, low_latency);
    let silence = Silence::open(&dev);
    if silence.is_none() {
        log("Silent keepalive stream refused: packets stop while nothing plays");
    }
    let base = AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK;
    // First choice (low-latency cables only): an IAudioClient3 loopback stream at the engine's minimum
    // period, so Windows hands over blocks of ~3 ms instead of 10 ms.
    if let (true, Ok(c3)) = (low_latency, dev.Activate::<IAudioClient3>(CLSCTX_ALL, None)) {
        if let Ok(mix) = c3.GetMixFormat() {
            let (mut def, mut fund, mut min, mut max) = (0u32, 0u32, 0u32, 0u32);
            let f = describe(mix);
            let ok = f.rate == RATE
                && c3.GetSharedModeEnginePeriod(mix, &mut def, &mut fund, &mut min, &mut max).is_ok()
                && min > 0
                && min < def
                && c3.InitializeSharedAudioStream(base, min, mix, None).is_ok();
            CoTaskMemFree(Some(mix as *const _));
            if ok {
                use windows::core::Interface;
                let client: IAudioClient = c3.cast()?;
                let event = Event::new()?;
                client.SetEventHandle(event.0)?;
                let capture: IAudioCaptureClient = client.GetService()?;
                client.Start()?;
                log(&format!("Low-latency loopback: {min} frames per block ({:?})", f));
                return Ok(Loopback { client, capture, event, fmt: f, _keepalive: keep, silence, engine_period_us: period_us, low_latency: low });
            }
            log("Low-latency loopback refused; using the 10 ms loopback");
        }
    }
    let client: IAudioClient = dev.Activate(CLSCTX_ALL, None)?;
    let want = pcm16(2, RATE);
    let fmt = match client.Initialize(
        AUDCLNT_SHAREMODE_SHARED,
        base | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
        200_000,
        0,
        &want,
        None,
    ) {
        Ok(()) => describe(&want),
        Err(e) => {
            log(&format!("Loopback with conversion refused ({e}); using the mix format"));
            let mix = client.GetMixFormat()?;
            let f = describe(mix);
            let r = client.Initialize(AUDCLNT_SHAREMODE_SHARED, base, 200_000, 0, mix, None);
            CoTaskMemFree(Some(mix as *const _));
            r?;
            if f.rate != RATE {
                return Err(windows::core::Error::new(
                    windows::Win32::Foundation::E_FAIL,
                    format!("format {} Hz : réglez le périphérique sur 48000 Hz", f.rate),
                ));
            }
            f
        }
    };
    let event = Event::new()?;
    client.SetEventHandle(event.0)?;
    let capture: IAudioCaptureClient = client.GetService()?;
    client.Start()?;
    Ok(Loopback { client, capture, event, fmt, _keepalive: keep, silence, engine_period_us: period_us, low_latency: low })
}

/// Interleaved ring with the capture time of its first frame.
struct Ring {
    data: VecDeque<i16>,
    channels: usize,
    head_ts: u64,
}

impl Ring {
    fn new(channels: usize) -> Ring {
        Ring { data: VecDeque::with_capacity(RATE as usize * channels), channels, head_ts: 0 }
    }
    fn frames(&self) -> usize {
        self.data.len() / self.channels
    }
    fn clear(&mut self) {
        let n = self.frames();
        self.drop_front(n);
    }
    fn end_ts(&self) -> u64 {
        self.head_ts + self.frames() as u64 * 1_000_000 / RATE as u64
    }
    fn drop_front(&mut self, frames: usize) {
        let n = (frames * self.channels).min(self.data.len());
        self.data.drain(..n);
        self.head_ts += frames as u64 * 1_000_000 / RATE as u64;
    }
}

/// The Windows volume and mute of a cable endpoint, applied by AudioRelay:
/// virtual cables ignore it (no hardware volume), so the volume keys would
/// otherwise do nothing in the headset.
struct Volume {
    ep: Option<windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume>,
    /// Gain applied now and the one to reach (ramped per packet).
    gain: f32,
    target: f32,
    last_poll: u64,
}

impl Volume {
    fn open(id: &str) -> Volume {
        let ep = devices::device_by_id(id).ok().and_then(|d| unsafe { d.Activate(CLSCTX_ALL, None) }.ok());
        let mut v = Volume { ep, gain: 1.0, target: 1.0, last_poll: 0 };
        v.poll(u64::MAX);
        v.gain = v.target;
        v
    }

    /// Reads the volume at most every 50 ms.
    fn poll(&mut self, now: u64) {
        if now != u64::MAX && now.saturating_sub(self.last_poll) < 50_000 {
            return;
        }
        self.last_poll = if now == u64::MAX { 0 } else { now };
        let Some(ep) = &self.ep else { return };
        unsafe {
            let muted = ep.GetMute().map(|b| b.as_bool()).unwrap_or(false);
            // The dB level follows the slider like Windows does on real cards.
            let db = ep.GetMasterVolumeLevel().unwrap_or(0.0);
            self.target = if muted { 0.0 } else { 10f32.powf(db / 20.0).clamp(0.0, 1.0) };
        }
    }

    /// Returns (previous gain, new gain) for the next packet.
    fn next(&mut self, now: u64) -> (f32, f32) {
        self.poll(now);
        let r = (self.gain, self.target);
        self.gain = self.target;
        r
    }
}

/// Scales one channel of interleaved samples, ramping `from` → `to` (no clicks).
fn ramp(samples: &mut [i16], stride: usize, offset: usize, frames: usize, (from, to): (f32, f32)) {
    if from == 1.0 && to == 1.0 {
        return;
    }
    let step = (to - from) / frames.max(1) as f32;
    for f in 0..frames {
        let i = f * stride + offset;
        samples[i] = (samples[i] as f32 * (from + step * (f + 1) as f32)) as i16;
    }
}

/// Last half second of Game (mono), for the delay measurement.
struct History {
    data: VecDeque<f32>,
    end_ts: u64,
}

impl History {
    fn new() -> History {
        History { data: VecDeque::with_capacity(HIST_FRAMES), end_ts: 0 }
    }
    /// Appends the frames the ring gained since it held `before` frames.
    fn push(&mut self, ring: &Ring, before: usize) {
        let n = ring.frames();
        let new = n.saturating_sub(before);
        for f in n - new..n {
            let v = (ring.data[2 * f] as f32 + ring.data[2 * f + 1] as f32) / 65536.0;
            self.data.push_back(v);
        }
        if self.data.len() > HIST_FRAMES {
            let extra = self.data.len() - HIST_FRAMES;
            self.data.drain(..extra);
        }
        self.end_ts = ring.end_ts();
    }
}

const HIST_FRAMES: usize = RATE as usize / 2;

/// One delay measurement: where does a 50 ms piece of the loopback sound
/// show up in the cable recording?
struct LagJob {
    a: Vec<f32>,
    a_end: u64,
    b: Vec<f32>,
    b_end: u64,
}

impl LagJob {
    const WINDOW: usize = 2400;
    /// Recent loopback audio left out, so the cable (later) has it too.
    const RESERVE: usize = 2400;

    fn new(a: &History, b: &History) -> Option<LagJob> {
        if a.data.len() < Self::WINDOW + Self::RESERVE || b.data.len() < HIST_FRAMES / 2 {
            return None;
        }
        Some(LagJob { a: a.data.iter().copied().collect(), a_end: a.end_ts, b: b.data.iter().copied().collect(), b_end: b.end_ts })
    }

    /// Returns (cable delay µs, correlation).
    fn run(&self) -> Option<(i64, f32)> {
        let fr = RATE as f64 / 1e6;
        let s = self.a.len() - Self::RESERVE - Self::WINDOW;
        let seg_ts = self.a_end as f64 - (self.a.len() - s) as f64 / fr;
        // Index in b of the same timestamp.
        let jb = self.b.len() as f64 - (self.b_end as f64 - seg_ts) * fr;
        let base = jb.round() as isize;
        let (lag, c) = audiorelay_core::lag::find_lag(&self.a[s..s + Self::WINDOW], &self.b, base, -480..=1920)?;
        let frames = (base + lag) as f64 - jb;
        Some(((frames / fr) as i64, c))
    }
}

/// Small-period capture on a cable's recording side: VAC allows a shared
/// stream at the engine's minimum period; VB-Cable only in exclusive mode.
unsafe fn open_cable(id: &str, vac: bool) -> Option<Loopback> {
    let dev = devices::device_by_id(id).ok()?;
    if vac {
        use windows::core::Interface;
        let c3: IAudioClient3 = dev.Activate(CLSCTX_ALL, None).ok()?;
        let mix = c3.GetMixFormat().ok()?;
        let f = describe(mix);
        let (mut def, mut fund, mut min, mut max) = (0u32, 0u32, 0u32, 0u32);
        let ok = f.rate == RATE
            && c3.GetSharedModeEnginePeriod(mix, &mut def, &mut fund, &mut min, &mut max).is_ok()
            && min > 0
            && c3.InitializeSharedAudioStream(AUDCLNT_STREAMFLAGS_EVENTCALLBACK, min, mix, None).is_ok();
        CoTaskMemFree(Some(mix as *const _));
        if !ok {
            log(&format!("VAC recording side: low-latency stream refused (format {f:?}, periods default {def} min {min})"));
            return None;
        }
        let client: IAudioClient = c3.cast().ok()?;
        let event = Event::new().ok()?;
        client.SetEventHandle(event.0).ok()?;
        let capture: IAudioCaptureClient = client.GetService().ok()?;
        client.Start().ok()?;
        log(&format!("VAC recording side: {min} frames per block (default {def}) ({f:?})"));
        return Some(Loopback { client, capture, event, fmt: f, _keepalive: None, silence: None, engine_period_us: 0, low_latency: true });
    }
    let formats = [pcm16(2, RATE), crate::local::pcm(2, 24), crate::local::pcm(2, 32)];
    let (client, fmt, frames) = crate::local::open_exclusive(&dev, &formats, "cable capture").ok()??;
    let capture: IAudioCaptureClient = client.GetService().ok()?;
    client.Start().ok()?;
    log(&format!("Cable recording side '{id}': exclusive, {frames} frames per period"));
    Some(Loopback { client, capture, event: Event::new().ok()?, fmt, _keepalive: None, silence: None, engine_period_us: 0, low_latency: true })
}

/// Drains one loopback stream into a ring. Returns the number of blocks
/// and frames read.
///
/// `fresh` is for loopback streams. Measured on a real PC: the Windows mixer
/// takes 10 ms at once from an ordinary app and the loopback hands that
/// block over within 0.1 ms, long before a sound card would play it (its
/// position timestamp is ~10 ms in the future). So the first frame of a
/// loopback block is new when it arrives, not one block old, and the rest
/// of the block is ahead of time. A cable's recording side is a real-time
/// stream instead: its first frame is one block old.
unsafe fn drain(lb: &Loopback, ring: &mut Ring, mono: bool, fresh: bool) -> windows::core::Result<(u32, u32)> {
    let (mut blocks, mut total) = (0u32, 0u32);
    loop {
        let n = lb.capture.GetNextPacketSize()?;
        if n == 0 {
            return Ok((blocks, total));
        }
        let mut data: *mut u8 = std::ptr::null_mut();
        let mut frames = 0u32;
        let mut flags = 0u32;
        let mut qpc = 0u64;
        lb.capture.GetBuffer(&mut data, &mut frames, &mut flags, None, Some(&mut qpc))?;
        blocks += 1;
        total += frames;
        let frames = frames as usize;
        let silent = flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 || data.is_null();
        let now = now_us();
        let ts = if fresh {
            now
        } else {
            // The first frame was captured at least `frames` ago; never
            // trust a later time from the driver.
            let latest = now.saturating_sub(frames as u64 * 1_000_000 / RATE as u64);
            if qpc > 0 { (qpc / 10).min(latest) } else { latest }
        };
        // Timestamp of the ring head, derived from this packet's timestamp.
        let before = ring.frames() as u64;
        ring.head_ts = ts.saturating_sub(before * 1_000_000 / RATE as u64);
        for f in 0..frames {
            let (l, r) = if silent { (0, 0) } else { (sample(data, &lb.fmt, f, 0), sample(data, &lb.fmt, f, 1)) };
            if mono {
                ring.data.push_back(((l as i32 + r as i32) / 2) as i16);
            } else {
                ring.data.push_back(l);
                ring.data.push_back(r);
            }
        }
        lb.capture.ReleaseBuffer(frames as u32)?;
        // Never keep more than 100 ms (Pi unreachable, etc.).
        let max = RATE as usize / 10;
        if ring.frames() > max {
            let extra = ring.frames() - max;
            ring.drop_front(extra);
        }
    }
}

/// `local` receives the packets while the local mode is running.
pub fn capture_thread(sh: Arc<Shared>, mut local: spsc::Producer) {
    let _com = ComGuard::new();
    let _mm = Mmcss::pro_audio();
    if _mm.is_none() {
        log("MMCSS Pro Audio unavailable for capture thread");
    }
    let mut buf = [0u8; proto::MAX_PACKET];
    let mut pkt = vec![0i16; 4096 * 3];
    let mut seq: u32 = 0;
    let mut local_seq: u32 = 0;
    let mut sent: u64 = 0;
    // Compressed sending (weak Wi-Fi on the receiver): one packet per 10 ms.
    let mut enc = codec::Encoder::new(RATE, 2, codec::GAME_BITRATE).zip(codec::Encoder::new(RATE, 1, codec::CHAT_BITRATE));
    let mut group_game: Vec<i16> = Vec::with_capacity(codec::MAX_FRAMES * 2);
    let mut group_chat: Vec<i16> = Vec::with_capacity(codec::MAX_FRAMES);
    let mut group_head = (0u32, 0u64);
    let mut coded = [0u8; 1200];
    let mut compressing = false;
    let mut sent_told: u64 = 0;

    while !sh.stop.load(Ordering::Relaxed) {
        wait_while_suspended(&sh);
        let gen = sh.device_gen.load(Ordering::Relaxed);
        let Some(lay) = devices::layout() else {
            set_capture_error(&sh, Some("Aucun câble virtuel : installez Virtual Audio Cable (voir le README)".into()));
            sleep_unless_stopped(&sh, 5000);
            continue;
        };
        let game = lay.game.clone();
        // Chat is optional: without its own cable it is mixed into Game.
        let chat = lay.chat.clone();
        let low = sh.low_latency_cables.load(Ordering::Relaxed);
        let opened = unsafe {
            open_loopback(&game.id, low).and_then(|g| match &chat {
                Some(c) => open_loopback(&c.id, low).map(|c| (g, Some(c))),
                None => Ok((g, None)),
            })
        };
        let (g, c) = match opened {
            Ok(v) => v,
            Err(e) => {
                log(&format!("Cannot open capture: {e}"));
                set_capture_error(&sh, Some(format!("Capture impossible : {}", e.message())));
                sleep_unless_stopped(&sh, 3000);
                continue;
            }
        };
        log(&format!(
            "Capturing Game='{}' ({:?}) Chat={:?}",
            game.name,
            g.fmt,
            chat.as_ref().map(|c| c.name.clone())
        ));
        {
            let mut st = sh.status.lock().unwrap();
            st.game = game.name.clone();
            st.chat = chat.as_ref().map(|c| c.name.clone()).unwrap_or_else(|| "mixé dans Game (pas de câble Chat séparé)".into());
            st.engine_period_us = g.engine_period_us;
            st.low_latency = g.low_latency;
            st.capture_error = None;
            st.cables = lay.describe();
        }
        // Capture latency reported to the receiver: mixer → loopback,
        // measured at 0.05 ms on a real PC.
        sh.link.capture_us.store(CAPTURE_US, Ordering::Relaxed);

        // Second path: the cables' recording side, with small blocks
        // (VAC: shared stream at the minimum period; VB-Cable: exclusive,
        // only with cable_capture = 1). The cable delays the sound a little:
        // that delay is measured against the loopback (same sound) and the
        // faster path wins.
        let vac = lay.kind == devices::CableKind::Vac;
        // Measured on a real PC: for ordinary apps the VAC loopback is the
        // fastest (~9 ms mixer → AudioRelay), its recording side ~14 ms
        // slower. Recording side only with cable_capture = 1.
        let use_rec = sh.cable_capture.load(Ordering::Relaxed);
        let cable_g = if use_rec { lay.game_rec.as_ref().and_then(|e| unsafe { open_cable(&e.id, vac) }) } else { None };
        let cable_c = match (&lay.chat_rec, &cable_g) {
            (Some(ch), Some(_)) => unsafe { open_cable(&ch.id, vac) },
            _ => None,
        };
        // Both cables, or none.
        let (cable_g, cable_c) = match (cable_g, cable_c, chat.is_some()) {
            (Some(g2), Some(c2), true) => (Some(g2), Some(c2)),
            (Some(g2), _, false) => (Some(g2), None),
            _ => (None, None),
        };
        if cable_g.is_none() && use_rec {
            log("Cable recording side: no low-latency stream; loopback only");
        }

        let mut vol_g = Volume::open(&game.id);
        let mut chat_live = false;
        let mut lb_game = Ring::new(2);
        let mut lb_chat = Ring::new(1);
        let mut cb_game = Ring::new(2);
        let mut cb_chat = Ring::new(1);
        let mut ticker = Ticker::new();
        let mut peak = [0u16; 3];
        let mut peak_at = now_us();
        let mut wake = WakeStats::default();
        let mut wake_report = now_us();
        let mut events: Vec<HANDLE> = vec![g.event.0];
        for l in [c.as_ref(), cable_g.as_ref(), cable_c.as_ref()].into_iter().flatten() {
            events.push(l.event.0);
        }
        let (mut lb_blocks, mut lb_frames, mut cb_blocks, mut cb_frames) = (0u64, 0u64, 0u64, 0u64);
        let (mut lb_chunk_us, mut cb_chunk_us) = (10_000i64, 0i64);
        // Delay measurement, in a helper thread (a few ms of maths).
        let mut hist_lb = History::new();
        let mut hist_cb = History::new();
        let (job_tx, job_rx) = std::sync::mpsc::channel::<LagJob>();
        let (res_tx, res_rx) = std::sync::mpsc::channel::<Option<(i64, f32)>>();
        if cable_g.is_some() {
            std::thread::Builder::new()
                .name("lag".into())
                .spawn(move || {
                    while let Ok(j) = job_rx.recv() {
                        let _ = res_tx.send(j.run());
                    }
                })
                .ok();
        }
        let mut last_job = now_us();
        let mut job_busy = false;
        let mut lags: VecDeque<i64> = VecDeque::new();
        let mut vb_delay: Option<i64> = None;
        let mut use_cable = false;
        let err = loop {
            if sh.stop.load(Ordering::Relaxed) || sh.device_gen.load(Ordering::Relaxed) != gen {
                break None;
            }
            // The loopback event only fires once per client period (10 ms):
            // poll every millisecond so each block leaves as soon as it exists.
            ticker.wait(&events);
            let woke = now_us();
            wake.tick(woke);
            if woke.saturating_sub(wake_report) > 10_000_000 {
                wake_report = woke;
                let (mean, max) = wake.take();
                if let Ok(mut st) = sh.status.try_lock() {
                    st.capture_wake_us = (mean as u32, max as u32);
                }
                if max > 5_000 {
                    log(&format!("Capture loop woke late: mean {mean} µs, max {max} µs"));
                }
            }
            let before = lb_game.frames();
            unsafe {
                g.feed_silence();
                if let Some(c) = &c {
                    c.feed_silence();
                }
            }
            match unsafe { drain(&g, &mut lb_game, false, true) } {
                Ok((b, f)) => {
                    lb_blocks += b as u64;
                    lb_frames += f as u64;
                }
                Err(e) => break Some(e),
            }
            if cable_g.is_some() {
                hist_lb.push(&lb_game, before);
            }
            if let Some(c) = &c {
                if let Err(e) = unsafe { drain(c, &mut lb_chat, true, true) } {
                    break Some(e);
                }
            }
            if let Some(cg) = &cable_g {
                let before = cb_game.frames();
                match unsafe { drain(cg, &mut cb_game, false, false) } {
                    Ok((b, f)) => {
                        cb_blocks += b as u64;
                        cb_frames += f as u64;
                    }
                    Err(e) => break Some(e),
                }
                hist_cb.push(&cb_game, before);
            }
            if let Some(cc) = &cable_c {
                if let Err(e) = unsafe { drain(cc, &mut cb_chat, true, false) } {
                    break Some(e);
                }
            }
            if lb_blocks >= 100 {
                lb_chunk_us = (lb_frames * 1_000_000 / lb_blocks / RATE as u64) as i64;
                lb_blocks = 0;
                lb_frames = 0;
            }
            if cb_blocks >= 300 {
                cb_chunk_us = (cb_frames * 1_000_000 / cb_blocks / RATE as u64) as i64;
                cb_blocks = 0;
                cb_frames = 0;
            }

            // VB-Cable delay: one measurement every second while there is sound.
            if let Ok(r) = res_rx.try_recv() {
                job_busy = false;
                if let Some((lag, corr)) = r {
                    // A negative delay means the loopback time was late: the
                    // cable side is then simply faster.
                    if corr > 0.8 && (-10_000..40_000).contains(&lag) {
                        lags.push_back(lag);
                        if lags.len() > 9 {
                            lags.pop_front();
                        }
                        let v: Vec<i64> = lags.iter().copied().collect();
                        let d = audiorelay_core::lag::median(&v);
                        if d != vb_delay && lags.len() >= 3 {
                            vb_delay = d;
                            if lags.len() == 3 {
                                log(&format!("VB-Cable delay measured: {} µs (cable blocks {} µs, loopback blocks {} µs)", d.unwrap_or(0), cb_chunk_us, lb_chunk_us));
                            }
                        }
                    }
                }
            }
            let now = now_us();
            if cable_g.is_some() && !job_busy && now.saturating_sub(last_job) > 1_000_000 {
                last_job = now;
                if let Some(j) = LagJob::new(&hist_lb, &hist_cb) {
                    job_busy = job_tx.send(j).is_ok();
                }
            }
            // Pick the path: the cable costs its delay (measured against the
            // loopback's arrival) plus its blocks, the loopback costs
            // nothing. 1 ms of hysteresis.
            if let (Some(d), true) = (vb_delay, cb_chunk_us > 0) {
                let cable_cost = d + cb_chunk_us;
                let want = if use_cable { cable_cost < 1_000 } else { cable_cost < -1_000 };
                if want != use_cable {
                    use_cable = want;
                    log(&format!("Capture path: {} (VB delay {d} µs, cable blocks {cb_chunk_us} µs, loopback blocks {lb_chunk_us} µs)", if want { "cable" } else { "loopback" }));
                }
            }
            if let Ok(mut st) = sh.status.try_lock() {
                st.capture_chunk_us = if use_cable { cb_chunk_us } else { lb_chunk_us } as u32;
                st.capture_path = match (use_cable, vb_delay, cable_g.is_some()) {
                    (true, Some(d), _) => format!("côté enregistrement du câble (délai du câble {:.1} ms)", d as f64 / 1000.0),
                    (false, Some(d), _) => format!("loopback (côté enregistrement : {:.1} ms de délai, plus lent)", d as f64 / 1000.0),
                    (false, None, true) => "loopback (mesure du côté enregistrement : en attente de son)".into(),
                    _ if vac => "loopback Virtual Audio Cable (le chemin le plus rapide)".into(),
                    _ => "loopback".into(),
                };
            }
            let (game_ring, chat_ring, shift) = if use_cable {
                lb_game.clear();
                lb_chat.clear();
                (&mut cb_game, &mut cb_chat, vb_delay.unwrap_or(0).max(0) as u64)
            } else {
                cb_game.clear();
                cb_chat.clear();
                (&mut lb_game, &mut lb_chat, 0)
            };

            let is_local = sh.local_active.load(Ordering::Relaxed);
            let fpp = if is_local { crate::local::FRAMES_PER_PACKET } else { sh.link.frames_per_packet() };
            if fpp == 0 {
                // Not connected: keep the rings short.
                game_ring.clear();
                chat_ring.clear();
                chat_live = false;
                continue;
            }
            // Chat comes in its own 10 ms blocks, out of step with Game's.
            // Taking whatever was there cut it into pieces (zeros, then
            // dropped backlog). Instead Chat runs a block behind Game, with
            // no gaps: start once a block plus a packet is queued, restart
            // only if it runs dry, trim if it piles up.
            let block = (if use_cable { cb_chunk_us } else { lb_chunk_us }.max(1_000) as usize * RATE as usize / 1_000_000).max(fpp);
            if c.is_some() {
                if !chat_live && chat_ring.frames() >= block + fpp {
                    chat_live = true;
                }
                if chat_ring.frames() > 3 * block + fpp {
                    let extra = chat_ring.frames() - block - fpp;
                    chat_ring.drop_front(extra);
                }
            }
            while game_ring.frames() >= fpp {
                // Time the sound left the Windows mixer.
                let ts = game_ring.head_ts.saturating_sub(shift);
                if chat_live && chat_ring.frames() < fpp {
                    chat_live = false;
                    log("Chat stream ran dry; re-buffering");
                }
                let chat_avail = if chat_live { fpp } else { 0 };
                for f in 0..fpp {
                    pkt[3 * f] = game_ring.data[2 * f];
                    pkt[3 * f + 1] = game_ring.data[2 * f + 1];
                    pkt[3 * f + 2] = if f < chat_avail { chat_ring.data[f] } else { 0 };
                    for c in 0..3 {
                        peak[c] = peak[c].max(pkt[3 * f + c].unsigned_abs());
                    }
                }
                let now = now_us();
                let g = vol_g.next(now);
                // Windows volume on Game only: Chat keeps Discord's own
                // volume (and the headset's ChatMix dial).
                ramp(&mut pkt[..fpp * 3], 3, 0, fpp, g);
                ramp(&mut pkt[..fpp * 3], 3, 1, fpp, g);
                game_ring.drop_front(fpp);
                chat_ring.drop_front(chat_avail);
                let now = now_us();
                let h = AudioHeader {
                    seq,
                    capture_ts: ts,
                    send_offset_us: (now as i64 - ts as i64).clamp(i16::MIN as i64, i16::MAX as i64) as i16,
                    codec: proto::Codec::Pcm16 as u8,
                    channels: proto::UPSTREAM_CHANNELS as u8,
                    frames: fpp as u16,
                    sample_rate: RATE,
                };
                if is_local {
                    if let Some(slot) = local.slot() {
                        let h = AudioHeader { seq: local_seq, ..h };
                        slot.len = proto::write_audio(&mut slot.data, proto::Kind::Audio, 0, &h, &pkt[..fpp * 3]);
                        slot.arrival = now;
                        local.commit();
                        local_seq = local_seq.wrapping_add(1);
                    }
                } else {
                    let want = enc.is_some() && codec::MAX_FRAMES % fpp == 0 && sh.link.compress.load(Ordering::Relaxed);
                    if want != compressing {
                        compressing = want;
                        group_game.clear();
                        group_chat.clear();
                        if let Some((g, c)) = enc.as_mut() {
                            g.reset();
                            c.reset();
                        }
                    }
                    if let (true, Some((eg, ec))) = (compressing, enc.as_mut()) {
                        if group_chat.is_empty() {
                            group_head = (seq, ts);
                        }
                        for f in 0..fpp {
                            group_game.push(pkt[3 * f]);
                            group_game.push(pkt[3 * f + 1]);
                            group_chat.push(pkt[3 * f + 2]);
                        }
                        // The sequence number counts 2.5 ms slots either way.
                        seq = seq.wrapping_add(1);
                        if group_chat.len() >= codec::MAX_FRAMES {
                            let end = eg.append(&group_game, &mut coded, 0).and_then(|at| ec.append(&group_chat, &mut coded, at));
                            if let Some(end) = end {
                                let h = AudioHeader {
                                    seq: group_head.0,
                                    capture_ts: group_head.1,
                                    send_offset_us: (now_us() as i64 - group_head.1 as i64).clamp(i16::MIN as i64, i16::MAX as i64) as i16,
                                    codec: proto::Codec::Opus as u8,
                                    frames: group_chat.len() as u16,
                                    ..h
                                };
                                if sh.link.send_audio_raw(&mut buf, &h, &coded[..end]) {
                                    sent += (group_chat.len() / fpp) as u64;
                                }
                            }
                            group_game.clear();
                            group_chat.clear();
                        }
                    } else if sh.link.send_audio(&mut buf, &h, &pkt[..fpp * 3]) {
                        seq = seq.wrapping_add(1);
                        sent += 1;
                    }
                }
            }
            if sent.wrapping_sub(sent_told) >= 400 {
                sent_told = sent;
                if let Ok(mut st) = sh.status.try_lock() {
                    st.packets_sent = sent;
                }
            }
            let now = now_us();
            if now.saturating_sub(peak_at) >= 1_000_000 {
                peak_at = now;
                if let Ok(mut st) = sh.status.try_lock() {
                    st.capture_peak = (peak[0], peak[1], peak[2]);
                }
                peak = [0; 3];
            }
        };
        unsafe {
            for l in [cable_g.as_ref(), cable_c.as_ref()].into_iter().flatten() {
                let _ = l.client.Stop();
            }
        }
        unsafe {
            let _ = g.client.Stop();
            if let Some(c) = &c {
                let _ = c.client.Stop();
            }
        }
        if let Some(e) = err {
            log(&format!("Capture stopped: {e}; reopening"));
            sleep_unless_stopped(&sh, 500);
        }
    }
}

fn set_capture_error(sh: &Shared, e: Option<String>) {
    sh.status.lock().unwrap().capture_error = e;
}

pub(crate) fn sleep_unless_stopped(sh: &Shared, ms: u64) {
    let mut t = 0;
    while t < ms && !sh.stop.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(50));
        t += 50;
    }
}

// ---------------------------------------------------------------------------
// Microphone playback into the virtual cable.

struct MicOut {
    client: IAudioClient,
    render: IAudioRenderClient,
    event: Event,
    buffer_frames: u32,
    period_frames: u32,
    /// Format of the render buffer (mono 16-bit, or the mix format in
    /// low-latency mode).
    fmt: Fmt,
    /// Low-latency stream on the cable's recording side (CABLE Output), so
    /// that Discord's capture also runs at the smallest engine period.
    _capture_keepalive: Option<IAudioClient>,
}

/// Writes mono i16 samples into a render buffer of format `fmt`.
unsafe fn write_mono(dst: *mut u8, fmt: &Fmt, src: &[i16]) {
    for (f, &v) in src.iter().enumerate() {
        let p = dst.add(f * fmt.block);
        for c in 0..fmt.channels {
            match fmt.kind {
                SampleKind::I16 => *(p as *mut i16).add(c) = v,
                SampleKind::F32 => *(p as *mut f32).add(c) = v as f32 / 32768.0,
                SampleKind::I32 => *(p as *mut i32).add(c) = (v as i32) << 16,
                SampleKind::I24 => {
                    let b = p.add(c * 3);
                    let x = (v as i32) << 8;
                    *b = x as u8;
                    *b.add(1) = (x >> 8) as u8;
                    *b.add(2) = (x >> 16) as u8;
                }
            }
        }
    }
}

/// Silent low-latency capture stream on the microphone's recording endpoint.
unsafe fn capture_keepalive(id: &str) -> Option<IAudioClient> {
    let dev = devices::device_by_id(id).ok()?;
    let c3: IAudioClient3 = dev.Activate(CLSCTX_ALL, None).ok()?;
    let mix = c3.GetMixFormat().ok()?;
    let (mut def, mut fund, mut min, mut max) = (0u32, 0u32, 0u32, 0u32);
    let ok = c3.GetSharedModeEnginePeriod(mix, &mut def, &mut fund, &mut min, &mut max).is_ok()
        && min > 0
        && min < def
        && c3.InitializeSharedAudioStream(0, min, mix, None).is_ok()
        && c3.Start().is_ok();
    CoTaskMemFree(Some(mix as *const _));
    if !ok {
        return None;
    }
    log(&format!("Low-latency mic recording side: {min} frames"));
    use windows::core::Interface;
    c3.cast().ok()
}

/// Keeps a render stream out of process loopback captures ("all sounds but
/// my own", what a full-screen share records). In the Windows SDK header
/// (audiosessiontypes.h) but missing from the `windows` crate. The sound
/// still reaches the endpoint, so the cable's recording side is unchanged.
const AUDCLNT_STREAMFLAGS_PREVENT_LOOPBACK_CAPTURE: u32 = 0x0100_0000;

/// Ordinary shared stream for the microphone: the mix format when the rate
/// matches (the case that was measured), else Windows converts from mono
/// 16-bit.
unsafe fn init_mic_out(dev: &IMMDevice, rate: u32, extra: u32) -> windows::core::Result<(IAudioClient, Fmt)> {
    let base = AUDCLNT_STREAMFLAGS_EVENTCALLBACK | extra;
    let client: IAudioClient = dev.Activate(CLSCTX_ALL, None)?;
    if let Ok(mix) = client.GetMixFormat() {
        let f = describe(mix);
        let ok = f.rate == rate && client.Initialize(AUDCLNT_SHAREMODE_SHARED, base, 0, 0, mix, None).is_ok();
        CoTaskMemFree(Some(mix as *const _));
        if ok {
            return Ok((client, f));
        }
    }
    // A failed Initialize leaves the client unusable: take a new one.
    let client: IAudioClient = dev.Activate(CLSCTX_ALL, None)?;
    let want = pcm16(1, rate);
    client.Initialize(AUDCLNT_SHAREMODE_SHARED, base | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, 0, 0, &want, None)?;
    Ok((client, describe(&want)))
}

unsafe fn open_mic_out(id: &str, source: Option<&devices::Endpoint>, rate: u32) -> windows::core::Result<MicOut> {
    let dev = devices::device_by_id(id)?;
    let cap_keep = source.and_then(|e| capture_keepalive(&e.id));
    // An ordinary shared stream on purpose. Measured on a real PC with a
    // sine played into a Virtual Audio Cable line and recorded on its other
    // side: a low-latency (IAudioClient3) stream comes out with blocks
    // played out of place, 22 times per second at a 144-frame period, at
    // every period at 48 frames, however full its buffer is. An ordinary
    // 10 ms stream comes out untouched. That was the crackling microphone.
    //
    // First choice: hidden from process loopback, so that a full-screen
    // share (Discord) does not send the voice a second time. Then the same
    // without the flag, in case a Windows version refuses it.
    let (client, fmt, hidden) = match init_mic_out(&dev, rate, AUDCLNT_STREAMFLAGS_PREVENT_LOOPBACK_CAPTURE) {
        Ok((c, f)) => (c, f, true),
        Err(e) => {
            log(&format!("Mic playback cannot be hidden from screen shares: {e}"));
            let (c, f) = init_mic_out(&dev, rate, 0)?;
            (c, f, false)
        }
    };
    let mut def = 0i64;
    let _ = client.GetDevicePeriod(Some(&mut def), None);
    let event = Event::new()?;
    client.SetEventHandle(event.0)?;
    let render: IAudioRenderClient = client.GetService()?;
    let buffer_frames = client.GetBufferSize()?;
    let period_frames = ((def.max(10_000) as u64 * rate as u64) / 10_000_000) as u32;
    client.Start()?;
    log(&format!("Mic playback: ordinary shared stream, period {period_frames} frames ({fmt:?}), hidden from screen shares: {hidden}"));
    Ok(MicOut { client, render, event, buffer_frames, period_frames: period_frames.max(1), fmt, _capture_keepalive: cap_keep })
}

/// Plays the microphone into the virtual cable: from the network (`queue`)
/// or, in local mode, from the headset on this PC (`local`).
pub fn mic_thread(sh: Arc<Shared>, mut queue: spsc::Consumer, mut local: spsc::Consumer) {
    let _com = ComGuard::new();
    let _mm = Mmcss::pro_audio();
    let mut jb: Option<JitterBuffer> = None;
    let mut scratch = vec![0i16; 48_000];

    while !sh.stop.load(Ordering::Relaxed) {
        wait_while_suspended(&sh);
        let gen = sh.device_gen.load(Ordering::Relaxed);
        let lay = devices::layout();
        let source = lay.as_ref().and_then(|l| l.mic_source.clone());
        let Some(sink) = lay.and_then(|l| l.mic_sink) else {
            sh.status.lock().unwrap().mic_error = Some("Pas de micro virtuel : panneau Virtual Audio Cable → Cables = 3 → Set".into());
            // Keep the queue empty meanwhile.
            queue.drain(|_| {});
            local.drain(|_| {});
            sleep_unless_stopped(&sh, 5000);
            continue;
        };
        let rate = sh.mic_rate.load(Ordering::Relaxed).max(8000);
        let out = match unsafe { open_mic_out(&sink.id, source.as_ref(), rate) } {
            Ok(o) => o,
            Err(e) => {
                log(&format!("Cannot open mic output: {e}"));
                sh.status.lock().unwrap().mic_error = Some(format!("Micro virtuel inaccessible : {}", e.message()));
                sleep_unless_stopped(&sh, 3000);
                continue;
            }
        };
        log(&format!("Mic playback into '{}' at {rate} Hz, buffer {} frames", sink.name, out.buffer_frames));
        {
            let mut st = sh.status.lock().unwrap();
            st.mic = source.as_ref().map(|e| e.name.clone()).unwrap_or_else(|| sink.name.clone());
            st.mic_error = None;
        }
        // Windows takes one period (10 ms) at once right before it
        // signals the event: keep one period plus 4 ms queued, so a late
        // wake-up never leaves it short.
        let target = (out.period_frames + rate * 4 / 1000).min(out.buffer_frames);
        let (mut mic_lat_sum, mut mic_lat_n) = (0i64, 0i64);
        let mut was_local = sh.local_active.load(Ordering::Relaxed);
        let mut mic_unpacker = codec::Unpacker::mic();
        let err: Option<windows::core::Error> = loop {
            if sh.stop.load(Ordering::Relaxed) || sh.device_gen.load(Ordering::Relaxed) != gen {
                break None;
            }
            unsafe {
                let _ = WaitForMultipleObjects(&[out.event.0], false, 20);
            }
            // Incoming microphone packets, from the network or the local headset.
            let is_local = sh.local_active.load(Ordering::Relaxed);
            if is_local != was_local {
                was_local = is_local;
                jb = None;
            }
            let (src, other) = if is_local { (&mut local, &mut queue) } else { (&mut queue, &mut local) };
            other.drain(|_| {});
            let mut reopen = false;
            src.drain(|d| {
                let Ok((_, mut r)) = proto::read_header(&d.data[..d.len]) else { return };
                let Ok((h, payload)) = proto::read_audio(&mut r) else { return };
                if h.channels != 1 || (h.codec != proto::Codec::Pcm16 as u8 && !codec::rate_supported(h.sample_rate)) {
                    return;
                }
                if h.sample_rate != rate {
                    sh.mic_rate.store(h.sample_rate, Ordering::Relaxed);
                    reopen = true;
                    return;
                }
                let need_new = jb.as_ref().is_none_or(|j| j.config().frames_per_packet != h.frames as usize || j.config().sample_rate != h.sample_rate);
                if need_new {
                    let min_us = if is_local { 1_000 } else { 3_000 };
                    // A voice with ticks is worse than a voice 2 ms later:
                    // cover 99.9 % of the packets instead of 99 %.
                    jb = Some(JitterBuffer::new(JitterConfig { coverage_permille: 999, ..JitterConfig::new(1, h.frames as usize, h.sample_rate, min_us) }));
                }
                let jb = jb.as_mut().unwrap();
                mic_unpacker.unpack(&h, payload, h.frames as usize, |p| {
                    let meta = PacketMeta { capture_ts: p.capture_ts, send_offset_us: p.send_offset_us, arrival: d.arrival };
                    jb.insert(p.seq, meta, p.payload);
                });
            });
            if reopen {
                jb = None;
                break None;
            }
            let padding = match unsafe { out.client.GetCurrentPadding() } {
                Ok(p) => p,
                Err(e) => break Some(e),
            };
            if padding >= target {
                continue;
            }
            let n = (target - padding) as usize;
            let n = n.min(scratch.len());
            match &mut jb {
                Some(j) => {
                    let now = now_us();
                    let info = j.read(&mut scratch[..n], n, now);
                    // Local packets carry this PC's clock: no offset.
                    if let (Some(m), true) = (info.meta, is_local || sh.link.offset_valid.load(Ordering::Relaxed)) {
                        let off = if is_local { 0 } else { sh.link.offset_us.load(Ordering::Relaxed) };
                        let captured = m.capture_ts as i64 - off + info.frame_offset as i64 * 1_000_000 / rate as i64;
                        let plays = now as i64 + padding as i64 * 1_000_000 / rate as i64;
                        let lat = plays - captured;
                        if lat > 0 && lat < 1_000_000 {
                            mic_lat_sum += lat;
                            mic_lat_n += 1;
                        }
                    }
                }
                None => scratch[..n].iter_mut().for_each(|s| *s = 0),
            }
            unsafe {
                match out.render.GetBuffer(n as u32) {
                    Ok(p) => {
                        write_mono(p, &out.fmt, &scratch[..n]);
                        let _ = out.render.ReleaseBuffer(n as u32, 0);
                    }
                    Err(e) => break Some(e),
                }
            }
            if mic_lat_n >= 100 {
                if let Ok(mut st) = sh.status.try_lock() {
                    st.mic_latency_us = (mic_lat_sum / mic_lat_n) as u32;
                }
                mic_lat_sum = 0;
                mic_lat_n = 0;
            }
            if let Ok(mut st) = sh.status.try_lock() {
                st.mic_fill_us = jb.as_ref().map(|j| (j.fill_frames().max(0) as u64 * 1_000_000 / rate as u64) as u32).unwrap_or(0);
                st.mic_underruns = jb.as_ref().map(|j| j.counters.underruns).unwrap_or(0);
            }
        };
        unsafe {
            let _ = out.client.Stop();
        }
        if let Some(e) = err {
            log(&format!("Mic output stopped: {e}; reopening"));
            sleep_unless_stopped(&sh, 500);
        }
    }
}
