//! Local mode ("passthrough"): the headset dongle is plugged into this PC.
//!
//! The Game/Chat cables are still captured the same way, but instead of
//! going to the network the packets go through a lock-free queue to this
//! thread, which plays them on the headset's own outputs at the smallest
//! Windows engine period. The headset microphone is captured here and sent
//! to the mic thread, which plays it into the virtual microphone as usual.
//! Apps keep their settings (Windows defaults, Discord): nothing to change.

use crate::audio::{describe, pcm16, sample, sleep_unless_stopped, ComGuard, Event, Fmt, Mmcss, SampleKind, Shared, Ticker, WakeStats, RATE};
use crate::devices::{self, LocalHeadset};
use crate::util::{log, now_us};
use audiorelay_core::jitter::{JitterBuffer, JitterConfig, PacketMeta};
use audiorelay_core::proto::{self, AudioHeader};
use audiorelay_core::spsc;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::{CoTaskMemFree, CLSCTX_ALL};

/// 1 ms packets between the capture thread and this one.
pub const FRAMES_PER_PACKET: usize = 48;

/// Smallest jitter margin: the loopback hands over blocks, the buffer
/// measures their spread and adds this on top.
const MIN_MARGIN_US: u32 = 500;

struct Out {
    client: IAudioClient,
    render: IAudioRenderClient,
    // Kept alive: the shared streams signal it (the loop polls).
    _event: Event,
    buffer_frames: u32,
    period_frames: u32,
    fmt: Fmt,
}

/// Exclusive stream at the device's minimum period, polled (no event):
/// the USB headset's shared-mode period is 10 ms, its exclusive one is
/// much smaller. Apps play into the cables, so nobody else needs it.
/// The format the driver itself runs at (Sound settings > Advanced), which
/// is the one exclusive mode is most likely to accept.
unsafe fn device_format(dev: &IMMDevice) -> Option<Vec<u8>> {
    use windows::Win32::System::Com::StructuredStorage::PropVariantClear;
    use windows::Win32::System::Com::STGM_READ;
    let store = dev.OpenPropertyStore(STGM_READ).ok()?;
    let mut pv = store.GetValue(&PKEY_AudioEngine_DeviceFormat).ok()?;
    let blob = pv.Anonymous.Anonymous.Anonymous.blob;
    let out = (!blob.pBlobData.is_null() && blob.cbSize as usize >= std::mem::size_of::<WAVEFORMATEX>())
        .then(|| std::slice::from_raw_parts(blob.pBlobData, blob.cbSize as usize).to_vec());
    let _ = PropVariantClear(&mut pv);
    out
}

/// WAVEFORMATEXTENSIBLE version of a PCM format.
fn extensible(f: &WAVEFORMATEX) -> Vec<u8> {
    use windows::Win32::Media::KernelStreaming::{KSDATAFORMAT_SUBTYPE_PCM, WAVE_FORMAT_EXTENSIBLE};
    let mut e = WAVEFORMATEXTENSIBLE::default();
    e.Format = *f;
    e.Format.wFormatTag = WAVE_FORMAT_EXTENSIBLE as u16;
    e.Format.cbSize = 22;
    e.Samples = WAVEFORMATEXTENSIBLE_0 { wValidBitsPerSample: f.wBitsPerSample };
    e.dwChannelMask = if f.nChannels == 1 { 4 } else { 3 };
    e.SubFormat = KSDATAFORMAT_SUBTYPE_PCM;
    let p = &e as *const WAVEFORMATEXTENSIBLE as *const u8;
    unsafe { std::slice::from_raw_parts(p, std::mem::size_of::<WAVEFORMATEXTENSIBLE>()).to_vec() }
}

fn raw(f: &WAVEFORMATEX) -> Vec<u8> {
    let p = f as *const WAVEFORMATEX as *const u8;
    unsafe { std::slice::from_raw_parts(p, std::mem::size_of::<WAVEFORMATEX>()).to_vec() }
}

/// Exclusive stream at the device's minimum period, polled (no event).
/// Tries the driver's own format first, then `formats` (plain and
/// WAVEFORMATEXTENSIBLE). Every refusal is logged. An error means that the
/// device itself does not work: no other format or mode is worth a try.
pub(crate) unsafe fn open_exclusive(dev: &IMMDevice, formats: &[WAVEFORMATEX], what: &str) -> windows::core::Result<Option<(IAudioClient, Fmt, u32)>> {
    let mut cands: Vec<Vec<u8>> = Vec::new();
    if let Some(d) = device_format(dev) {
        cands.push(d);
    }
    for f in formats {
        cands.push(raw(f));
        cands.push(extensible(f));
    }
    for bytes in &cands {
        let want = bytes.as_ptr() as *const WAVEFORMATEX;
        let fd = describe(want);
        let label = format!("{}ch {}Hz {:?}", fd.channels, fd.rate, fd.kind);
        if fd.rate != RATE {
            log(&format!("{what}: exclusive {label}: not 48 kHz, skipped"));
            continue;
        }
        let Ok(client) = dev.Activate::<IAudioClient>(CLSCTX_ALL, None) else { return Ok(None) };
        let hr = client.IsFormatSupported(AUDCLNT_SHAREMODE_EXCLUSIVE, want, None);
        if hr.is_err() {
            log(&format!("{what}: exclusive {label} not supported ({hr:?})"));
            continue;
        }
        let (mut def, mut min) = (0i64, 0i64);
        if client.GetDevicePeriod(Some(&mut def), Some(&mut min)).is_err() || min <= 0 {
            log(&format!("{what}: no device period"));
            continue;
        }
        log(&format!("{what}: device periods default {} µs, minimum {} µs", def / 10, min / 10));
        // Buffer of at least 3 periods and 20 ms, polled every millisecond.
        // Only what is queued (the padding) adds latency, so a large buffer
        // costs nothing and survives a late wake-up without a gap.
        let mut period = min;
        let k = ((200_000 + period - 1) / period).max(3);
        let mut r = client.Initialize(AUDCLNT_SHAREMODE_EXCLUSIVE, 0, k * period, period, want, None);
        let mut client = client;
        if let Err(e) = &r {
            if e.code() == AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED {
                let frames = client.GetBufferSize().unwrap_or(0) as i64;
                period = (10_000_000 * frames / k + RATE as i64 - 1) / RATE as i64;
                let Ok(c) = dev.Activate::<IAudioClient>(CLSCTX_ALL, None) else { return Ok(None) };
                client = c;
                r = client.Initialize(AUDCLNT_SHAREMODE_EXCLUSIVE, 0, k * period, period, want, None);
            }
        }
        match r {
            Ok(()) => {
                let frames = ((period as u64 * RATE as u64) / 10_000_000).max(1) as u32;
                let buf = client.GetBufferSize().unwrap_or(0);
                log(&format!("{what}: exclusive, period {frames} frames ({} µs), buffer {buf} frames ({fd:?})", period / 10));
                return Ok(Some((client, fd, frames)));
            }
            Err(e) => {
                log(&format!("{what}: exclusive {label} refused: {e}"));
                if not_working(&e) {
                    return Err(e);
                }
            }
        }
    }
    Ok(None)
}

/// A USB headset that is not back yet after a sleep: the driver gives up
/// after a long timeout (ERROR_OPERATION_ABORTED, 22 s seen on a real PC),
/// then reports ERROR_GEN_FAILURE or a device gone
/// (AUDCLNT_E_DEVICE_INVALIDATED).
fn not_working(e: &windows::core::Error) -> bool {
    matches!(e.code().0 as u32, 0x8007_03E3 | 0x8007_001F | 0x8889_0004)
}

pub(crate) fn pcm(channels: u16, bits: u16) -> WAVEFORMATEX {
    let mut f = pcm16(channels, RATE);
    f.wBitsPerSample = bits;
    f.nBlockAlign = channels * bits / 8;
    f.nAvgBytesPerSec = RATE * f.nBlockAlign as u32;
    f
}

/// Exclusive first, then the engine's minimum period (IAudioClient3), else
/// a plain shared stream converted from 48 kHz 16-bit stereo.
unsafe fn open_out(id: &str, channels: u16) -> windows::core::Result<Out> {
    use windows::core::Interface;
    let dev = devices::device_by_id(id)?;
    let formats = [pcm(channels, 16), pcm(channels, 24), pcm(if channels == 1 { 2 } else { 1 }, 16)];
    if let Some((client, fmt, period_frames)) = open_exclusive(&dev, &formats, "Local output")? {
        let render: IAudioRenderClient = client.GetService()?;
        let buffer_frames = client.GetBufferSize()?;
        // Start with silence in the buffer.
        if let Ok(p) = render.GetBuffer(buffer_frames) {
            std::ptr::write_bytes(p, 0, buffer_frames as usize * fmt.block);
            let _ = render.ReleaseBuffer(buffer_frames, 0);
        }
        client.Start()?;
        return Ok(Out { client, render, _event: Event::new()?, buffer_frames, period_frames, fmt });
    }
    if let Ok(c3) = dev.Activate::<IAudioClient3>(CLSCTX_ALL, None) {
        if let Ok(mix) = c3.GetMixFormat() {
            let f = describe(mix);
            let (mut def, mut fund, mut min, mut max) = (0u32, 0u32, 0u32, 0u32);
            let ok = f.rate == RATE
                && c3.GetSharedModeEnginePeriod(mix, &mut def, &mut fund, &mut min, &mut max).is_ok()
                && min > 0
                && c3.InitializeSharedAudioStream(AUDCLNT_STREAMFLAGS_EVENTCALLBACK, min, mix, None).is_ok();
            CoTaskMemFree(Some(mix as *const _));
            if ok {
                let client: IAudioClient = c3.cast()?;
                let event = Event::new()?;
                client.SetEventHandle(event.0)?;
                let render: IAudioRenderClient = client.GetService()?;
                let buffer_frames = client.GetBufferSize()?;
                client.Start()?;
                log(&format!("Local output: {min} frames per period, default {def} ({f:?})"));
                return Ok(Out { client, render, _event: event, buffer_frames, period_frames: min, fmt: f });
            }
        }
    }
    let want = pcm16(2, RATE);
    let flags = AUDCLNT_STREAMFLAGS_EVENTCALLBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
    let client: IAudioClient = dev.Activate(CLSCTX_ALL, None)?;
    let mut def = 0i64;
    let _ = client.GetDevicePeriod(Some(&mut def), None);
    client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 0, 0, &want, None)?;
    let event = Event::new()?;
    client.SetEventHandle(event.0)?;
    let render: IAudioRenderClient = client.GetService()?;
    let buffer_frames = client.GetBufferSize()?;
    let period_frames = ((def.max(10_000) as u64 * RATE as u64) / 10_000_000) as u32;
    client.Start()?;
    log(&format!("Local output: shared stream, period {period_frames} frames"));
    Ok(Out { client, render, _event: event, buffer_frames, period_frames: period_frames.max(1), fmt: describe(&want) })
}

struct MicIn {
    client: IAudioClient,
    capture: IAudioCaptureClient,
    fmt: Fmt,
}

/// Headset microphone, polled: minimum period when the mix format is
/// 48 kHz, else converted to 48 kHz mono 16-bit.
unsafe fn open_mic(id: &str) -> windows::core::Result<MicIn> {
    use windows::core::Interface;
    let dev = devices::device_by_id(id)?;
    if let Some((client, fmt, _)) = open_exclusive(&dev, &[pcm(1, 16), pcm(2, 16), pcm(1, 24), pcm(2, 24)], "Local mic")? {
        let capture: IAudioCaptureClient = client.GetService()?;
        client.Start()?;
        return Ok(MicIn { client, capture, fmt });
    }
    if let Ok(c3) = dev.Activate::<IAudioClient3>(CLSCTX_ALL, None) {
        if let Ok(mix) = c3.GetMixFormat() {
            let f = describe(mix);
            let (mut def, mut fund, mut min, mut max) = (0u32, 0u32, 0u32, 0u32);
            let ok = f.rate == RATE
                && c3.GetSharedModeEnginePeriod(mix, &mut def, &mut fund, &mut min, &mut max).is_ok()
                && min > 0
                && c3.InitializeSharedAudioStream(0, min, mix, None).is_ok();
            CoTaskMemFree(Some(mix as *const _));
            if ok {
                let client: IAudioClient = c3.cast()?;
                let capture: IAudioCaptureClient = client.GetService()?;
                client.Start()?;
                log(&format!("Local mic: {min} frames per period ({f:?})"));
                return Ok(MicIn { client, capture, fmt: f });
            }
        }
    }
    let want = pcm16(1, RATE);
    let client: IAudioClient = dev.Activate(CLSCTX_ALL, None)?;
    let flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
    client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 100_000, 0, &want, None)?;
    let capture: IAudioCaptureClient = client.GetService()?;
    client.Start()?;
    log("Local mic: shared stream");
    Ok(MicIn { client, capture, fmt: describe(&want) })
}

/// Writes one frame given as i16 per channel (`get(c)`) into a render buffer.
#[inline]
unsafe fn put(dst: *mut u8, fmt: &Fmt, f: usize, get: impl Fn(usize) -> i16) {
    let p = dst.add(f * fmt.block);
    for c in 0..fmt.channels {
        let v = get(c);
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

fn set_off(sh: &Shared, err: Option<String>) {
    sh.local_active.store(false, Ordering::Relaxed);
    let mut st = sh.status.lock().unwrap();
    st.local_headset.clear();
    st.local_latency_us = 0;
    st.local_error = err;
}

fn current(sh: &Shared) -> Option<LocalHeadset> {
    if !sh.local_enabled.load(Ordering::Relaxed) || sh.suspended.load(Ordering::Relaxed) {
        return None;
    }
    let filter = sh.local_filter.lock().unwrap().clone();
    devices::find_local(&filter)
}

/// How long the headset must have been there, unchanged, before it is
/// opened. Its outputs and microphone show up one after the other; right
/// after a sleep, opening it too early can block its driver for a minute.
fn settle_us(hs: &LocalHeadset, just_woke: bool) -> u64 {
    match (hs.chat.is_some() && hs.mic.is_some(), just_woke) {
        (true, false) => 500_000,
        (true, true) => 2_000_000,
        (false, false) => 2_000_000,
        (false, true) => 5_000_000,
    }
}

fn ids(hs: &LocalHeadset) -> [Option<String>; 3] {
    [Some(&hs.game), hs.chat.as_ref(), hs.mic.as_ref()].map(|e| e.map(|e| e.id.clone()))
}

/// Sets the Windows defaults back to the cables when one of them points
/// at the local headset.
fn keep_defaults(hs: &LocalHeadset) -> bool {
    let ids: Vec<&str> = [Some(&hs.game), hs.chat.as_ref(), hs.mic.as_ref()].into_iter().flatten().map(|e| e.id.as_str()).collect();
    if devices::defaults().iter().any(|d| ids.contains(&d.as_str())) {
        log("Windows moved its defaults to the headset; restoring the cables");
        devices::set_windows_defaults();
        return true;
    }
    false
}

pub fn local_thread(sh: Arc<Shared>, mut audio: spsc::Consumer, mut mic: spsc::Producer) {
    let _com = ComGuard::new();
    let _mm = Mmcss::pro_audio();
    let mut scratch = vec![0i16; 48_000 * 3];

    // The headset seen last, and since when.
    let mut seen: Option<([Option<String>; 3], u64)> = None;
    // Openings in a row without the microphone.
    let mut mic_failures = 0u32;

    while !sh.stop.load(Ordering::Relaxed) {
        let Some(hs) = current(&sh) else {
            seen = None;
            if sh.local_active.load(Ordering::Relaxed) {
                log("Local mode off");
            }
            set_off(&sh, None);
            audio.drain(|_| {});
            sleep_unless_stopped(&sh, 1000);
            continue;
        };
        let (now, woke) = (now_us(), sh.woke_at.load(Ordering::Relaxed));
        let key = ids(&hs);
        let since = match &seen {
            Some((k, t)) if *k == key => *t,
            _ => {
                seen = Some((key, now));
                now
            }
        };
        let just_woke = woke != 0 && now.saturating_sub(woke) < 60_000_000;
        if now.saturating_sub(since.max(woke)) < settle_us(&hs, just_woke) {
            audio.drain(|_| {});
            sleep_unless_stopped(&sh, 100);
            continue;
        }
        // Windows moves its defaults to a headset that appears: put them
        // back on the cables (which play on the headset) before opening it,
        // so that apps leave it and the exclusive streams can open.
        if keep_defaults(&hs) {
            sleep_unless_stopped(&sh, 500);
        }
        let opened = unsafe {
            open_out(&hs.game.id, 2).and_then(|g| match &hs.chat {
                Some(c) => open_out(&c.id, 1).map(|c| (g, Some(c))),
                None => Ok((g, None)),
            })
        };
        let (game, chat) = match opened {
            Ok(v) => v,
            Err(e) => {
                log(&format!("Cannot open the local headset: {e}"));
                // 0x8889000A = AUDCLNT_E_DEVICE_IN_USE.
                // Start the wait for a steady headset again.
                seen = None;
                let why = if not_working(&e) {
                    "il ne répond pas encore (sortie de veille ?), nouvel essai dans 3 s. Si ça dure, débranche et rebranche le dongle USB".to_string()
                } else if e.code().0 as u32 == 0x8889_000A {
                    "occupé par un autre programme, ou par un ancien AudioRelay bloqué. Débranche et rebranche le dongle USB, sinon redémarre le PC".to_string()
                } else if e.message().is_empty() {
                    format!("erreur {:#010X}", e.code().0 as u32)
                } else {
                    e.message()
                };
                set_off(&sh, Some(format!("Casque local inaccessible : {why}")));
                sleep_unless_stopped(&sh, 3000);
                continue;
            }
        };
        let mic_in = hs.mic.as_ref().and_then(|m| match unsafe { open_mic(&m.id) } {
            Ok(v) => Some(v),
            Err(e) => {
                log(&format!("Cannot open the local mic: {e}"));
                None
            }
        });
        mic_failures = if hs.mic.is_some() && mic_in.is_none() { mic_failures + 1 } else { 0 };
        let retry_mic = (1..=3).contains(&mic_failures);
        log(&format!(
            "Local mode on: Game='{}' Chat={:?} Mic={:?}",
            hs.game.name,
            hs.chat.as_ref().map(|c| &c.name),
            hs.mic.as_ref().map(|m| &m.name)
        ));
        {
            let mut st = sh.status.lock().unwrap();
            st.local_headset = hs.game.name.clone();
            st.local_error = None;
            st.local_underruns = 0;
            st.local_packets = 0;
        }
        audio.drain(|_| {});
        sh.local_active.store(true, Ordering::Relaxed);

        let mut jb = JitterBuffer::new(JitterConfig::new(3, FRAMES_PER_PACKET, RATE, MIN_MARGIN_US));
        // Queue one device period plus 3 ms of headroom (we poll every ms).
        // The target is fixed on purpose: one that follows the wake-up
        // times makes the queue jump, and every jump is a gap or a pile-up
        // in the jitter buffer (heard as crackles, build 31).
        let headroom = |o: &Out| (o.period_frames + (o.period_frames / 2).max(96) + 48).min(o.buffer_frames);
        let target = headroom(&game);
        let chat_target = chat.as_ref().map(headroom).unwrap_or(0);
        let mut ticker = Ticker::new();
        let mut wake = WakeStats::default();
        let mut wake_report = now_us();
        // Gaps the jitter buffer cannot see: an output that ran empty, Chat
        // audio thrown away.
        let mut glitches = 0u32;
        let mut peak = [0u16; 3];
        let mut started = false;
        // The device checks enumerate the Windows endpoints, which takes
        // tens of milliseconds: they run in a helper thread, never in the
        // audio loop.
        let gone = Arc::new(AtomicBool::new(false));
        let done = Arc::new(AtomicBool::new(false));
        let checker = {
            let (sh, hs, gone, done) = (sh.clone(), hs.clone(), gone.clone(), done.clone());
            std::thread::Builder::new()
                .name("local-check".into())
                .spawn(move || {
                    let _com = ComGuard::new();
                    let mut n = 0u32;
                    while !done.load(Ordering::Relaxed) && !sh.stop.load(Ordering::Relaxed) {
                        std::thread::sleep(std::time::Duration::from_millis(100));
                        n += 1;
                        if n % 10 != 0 {
                            continue;
                        }
                        // Still plugged in and still wanted?
                        // And did Chat or the microphone show up late?
                        let late = |h: &LocalHeadset| (hs.chat.is_none() && h.chat.is_some()) || (hs.mic.is_none() && h.mic.is_some());
                        if current(&sh).is_none_or(|h| h.game.id != hs.game.id || late(&h)) {
                            gone.store(true, Ordering::Relaxed);
                            return;
                        }
                        if retry_mic && n >= 50 {
                            log("Headset opened without its microphone; trying again");
                            gone.store(true, Ordering::Relaxed);
                            return;
                        }
                        if keep_defaults(&hs) {
                            log("Defaults restored while in local mode");
                        }
                    }
                })
                .ok()
        };
        let mut chat_fifo: VecDeque<i16> = VecDeque::with_capacity(4096);
        let mut mic_ring: VecDeque<i16> = VecDeque::with_capacity(4096);
        let mut mic_ts = 0u64;
        let mut mic_seq = 0u32;
        let (mut lat_sum, mut lat_n) = (0i64, 0i64);
        let err: Option<windows::core::Error> = 'run: loop {
            if sh.stop.load(Ordering::Relaxed) {
                break None;
            }
            ticker.wait(&[]);
            let now = now_us();
            wake.tick(now);
            if now.saturating_sub(wake_report) > 10_000_000 {
                wake_report = now;
                let (mean, max) = wake.take();
                if let Ok(mut st) = sh.status.try_lock() {
                    st.local_wake_us = (mean as u32, max as u32);
                }
                if max > 5_000 {
                    log(&format!("Local loop woke late: mean {mean} µs, max {max} µs (queue {target} frames)"));
                }
            }
            if gone.load(Ordering::Relaxed) || sh.suspended.load(Ordering::Relaxed) {
                break None;
            }
            audio.drain(|d| {
                let Ok((_, mut r)) = proto::read_header(&d.data[..d.len]) else { return };
                let Ok((h, payload)) = proto::read_audio(&mut r) else { return };
                if h.channels != 3 || h.frames as usize != FRAMES_PER_PACKET {
                    return;
                }
                let meta = PacketMeta { capture_ts: h.capture_ts, send_offset_us: h.send_offset_us, arrival: d.arrival };
                jb.insert(h.seq, meta, payload);
            });

            // Game (and Chat when the headset has no separate Chat output).
            let padding = match unsafe { game.client.GetCurrentPadding() } {
                Ok(p) => p,
                Err(e) => break Some(e),
            };
            if padding == 0 && started {
                glitches += 1;
            }
            if padding < target {
                started = true;
                let n = ((target - padding) as usize).min(scratch.len() / 3);
                let info = jb.read(&mut scratch[..n * 3], n, now);
                if let Some(m) = info.meta {
                    let captured = m.capture_ts as i64 + info.frame_offset as i64 * 1_000_000 / RATE as i64;
                    let plays = now as i64 + padding as i64 * 1_000_000 / game.fmt.rate as i64;
                    let lat = plays - captured;
                    if lat > 0 && lat < 1_000_000 {
                        lat_sum += lat;
                        lat_n += 1;
                    }
                }
                let mixed = chat.is_none();
                unsafe {
                    match game.render.GetBuffer(n as u32) {
                        Ok(p) => {
                            for f in 0..n {
                                let s = &scratch[3 * f..3 * f + 3];
                                for c in 0..3 {
                                    peak[c] = peak[c].max(s[c].unsigned_abs());
                                }
                                put(p, &game.fmt, f, |c| {
                                    let v = s[c.min(1)];
                                    if mixed { v.saturating_add(s[2]) } else { v }
                                });
                            }
                            let _ = game.render.ReleaseBuffer(n as u32, 0);
                        }
                        Err(e) => break 'run Some(e),
                    }
                }
                if !mixed {
                    for f in 0..n {
                        chat_fifo.push_back(scratch[3 * f + 2]);
                    }
                }
            }

            // Chat output: same USB clock as Game, fed from a short FIFO.
            if let Some(c) = &chat {
                let cp = match unsafe { c.client.GetCurrentPadding() } {
                    Ok(p) => p,
                    Err(e) => break Some(e),
                };
                let n = (chat_target.saturating_sub(cp) as usize).min(chat_fifo.len());
                if n > 0 {
                    unsafe {
                        match c.render.GetBuffer(n as u32) {
                            Ok(p) => {
                                for f in 0..n {
                                    let v = chat_fifo[f];
                                    put(p, &c.fmt, f, |_| v);
                                }
                                let _ = c.render.ReleaseBuffer(n as u32, 0);
                            }
                            Err(e) => break 'run Some(e),
                        }
                    }
                    chat_fifo.drain(..n);
                }
                let max = 2 * chat_target as usize + FRAMES_PER_PACKET;
                if chat_fifo.len() > max {
                    let extra = chat_fifo.len() - chat_target as usize;
                    chat_fifo.drain(..extra);
                    glitches += 1;
                }
            }

            // Headset microphone → 1 ms packets for the mic thread.
            if let Some(m) = &mic_in {
                loop {
                    let next = match unsafe { m.capture.GetNextPacketSize() } {
                        Ok(n) => n,
                        Err(e) => break 'run Some(e),
                    };
                    if next == 0 {
                        break;
                    }
                    let mut data: *mut u8 = std::ptr::null_mut();
                    let (mut frames, mut flags, mut qpc) = (0u32, 0u32, 0u64);
                    if let Err(e) = unsafe { m.capture.GetBuffer(&mut data, &mut frames, &mut flags, None, Some(&mut qpc)) } {
                        break 'run Some(e);
                    }
                    let silent = flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 || data.is_null();
                    let latest = now_us().saturating_sub(frames as u64 * 1_000_000 / RATE as u64);
                    let ts = if qpc > 0 { (qpc / 10).min(latest) } else { latest };
                    mic_ts = ts.saturating_sub(mic_ring.len() as u64 * 1_000_000 / RATE as u64);
                    for f in 0..frames as usize {
                        // First channel only: a headset mic is mono.
                        mic_ring.push_back(if silent { 0 } else { unsafe { sample(data, &m.fmt, f, 0) } });
                    }
                    let _ = unsafe { m.capture.ReleaseBuffer(frames) };
                }
                while mic_ring.len() >= FRAMES_PER_PACKET {
                    let pkt: Vec<i16> = mic_ring.drain(..FRAMES_PER_PACKET).collect();
                    let ts = mic_ts;
                    mic_ts += FRAMES_PER_PACKET as u64 * 1_000_000 / RATE as u64;
                    let Some(slot) = mic.slot() else { continue };
                    let h = AudioHeader {
                        seq: mic_seq,
                        capture_ts: ts,
                        send_offset_us: now.saturating_sub(ts).min(i16::MAX as u64) as i16,
                        codec: proto::Codec::Pcm16 as u8,
                        channels: 1,
                        frames: FRAMES_PER_PACKET as u16,
                        sample_rate: RATE,
                    };
                    slot.len = proto::write_audio(&mut slot.data, proto::Kind::Mic, 0, &h, &pkt);
                    slot.arrival = now;
                    mic.commit();
                    mic_seq = mic_seq.wrapping_add(1);
                }
            }

            if lat_n >= 200 {
                if let Ok(mut st) = sh.status.try_lock() {
                    st.local_latency_us = (lat_sum / lat_n) as u32 + sh.link.capture_us.load(Ordering::Relaxed);
                    st.local_underruns = jb.counters.underruns + glitches;
                    st.local_packets = jb.counters.received;
                    st.local_peak = (peak[0], peak[1], peak[2]);
                    peak = [0; 3];
                }
                lat_sum = 0;
                lat_n = 0;
            }
        };
        unsafe {
            let _ = game.client.Stop();
            if let Some(c) = &chat {
                let _ = c.client.Stop();
            }
            if let Some(m) = &mic_in {
                let _ = m.client.Stop();
            }
        }
        done.store(true, Ordering::Relaxed);
        if let Some(c) = checker {
            let _ = c.join();
        }
        set_off(&sh, None);
        seen = None;
        match err {
            Some(e) => {
                log(&format!("Local mode stopped: {e}"));
                sleep_unless_stopped(&sh, 500);
            }
            None => {
                log("Local mode off (headset unplugged or mode disabled)");
                // Windows may have moved its defaults to the headset while it
                // was plugged in: put them back on the cables.
                if sh.local_enabled.load(Ordering::Relaxed) && !sh.suspended.load(Ordering::Relaxed) && current(&sh).is_none() {
                    devices::set_windows_defaults();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::Endpoint;

    fn ep(id: &str) -> Endpoint {
        Endpoint { id: id.into(), name: String::new(), desc: String::new(), render: true }
    }

    #[test]
    fn waits_longer_for_a_partial_headset_and_after_a_sleep() {
        let full = LocalHeadset { game: ep("g"), chat: Some(ep("c")), mic: Some(ep("m")) };
        let part = LocalHeadset { game: ep("c"), chat: None, mic: None };
        assert!(settle_us(&full, false) < settle_us(&full, true));
        assert!(settle_us(&full, true) < settle_us(&part, true));
        assert_ne!(ids(&full), ids(&part));
    }

    #[test]
    fn tells_a_dead_device_from_a_refused_format() {
        let e = |c: u32| windows::core::Error::from_hresult(windows::core::HRESULT(c as i32));
        assert!(not_working(&e(0x8007_03E3)));
        assert!(!not_working(&e(0x8889_0008)));
        assert!(!not_working(&e(0x8889_000A)));
    }
}
