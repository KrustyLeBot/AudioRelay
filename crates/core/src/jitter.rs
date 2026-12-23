//! Adaptive jitter buffer with built-in clock drift compensation.
//!
//! One instance per incoming stream (each PC on the Pi, the microphone on the
//! PC). It is single-threaded and allocation-free after construction, so it can
//! live inside a real-time audio loop.
//!
//! The stream is addressed in frames: frame `f` belongs to packet `f / fpp`.
//! `read_pos` is the next frame to play, `newest_end` the end of the newest
//! packet received; `fill = newest_end - read_pos` is how much audio is queued.
//!
//! Control loop (every quarter of a second):
//! * the smallest `fill` seen right after each read is compared with a safety
//!   `margin`. Too much audio queued: play slightly faster (0.4–1 %) until the
//!   excess is gone. Too little: slightly slower. The read position is
//!   fractional and samples are linearly interpolated, so the correction is a
//!   tiny pitch change instead of the clicks of dropped/repeated samples. This one mechanism both shrinks the buffer when the
//!   network is calm and compensates the clock drift between the sender's
//!   sound card and ours (a faster sender makes `fill` grow, so we drop).
//! * `margin` follows the measured network jitter: every packet's delay
//!   (arrival − capture time) is compared with the smallest delay of the
//!   last 5–10 s, and the 99th percentile of that excess, plus the minimum
//!   margin, is the target. The control keeps the *jitter-free* slack (slack
//!   + excess) at that target, so a packet late by the p99 excess still has
//!   the minimum margin. A small extra guard grows when the buffer runs dry
//!   and decays after each second of calm.
//!
//! When the buffer runs dry we stop advancing (we wait for the late packets
//! instead of skipping them) and play a short fade-out of the last sample.
//! Real losses (a hole followed by newer packets) are concealed the same way.

pub const MAX_CHANNELS: usize = 4;

#[derive(Debug, Clone, Copy)]
pub struct JitterConfig {
    pub channels: usize,
    pub frames_per_packet: usize,
    pub sample_rate: u32,
    /// Ring capacity in packets.
    pub slots: usize,
    /// Lowest safety margin, in frames.
    pub min_margin_frames: u32,
    /// Highest safety margin, in frames.
    pub max_margin_frames: u32,
    /// Share of packets the margin covers, in per mille (990 = p99). Lower
    /// values give less latency and accept a short gap on rare spikes.
    pub coverage_permille: u32,
}

impl JitterConfig {
    pub fn new(channels: usize, frames_per_packet: usize, sample_rate: u32, min_margin_us: u32) -> Self {
        let us = |v: u32| (v as u64 * sample_rate as u64 / 1_000_000) as u32;
        JitterConfig {
            channels,
            frames_per_packet,
            sample_rate,
            slots: (sample_rate as usize / 4 / frames_per_packet).clamp(16, 256),
            min_margin_frames: us(min_margin_us),
            max_margin_frames: us(40_000),
            coverage_permille: 990,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PacketMeta {
    /// Sender clock (µs) of the packet's first frame.
    pub capture_ts: u64,
    pub send_offset_us: i16,
    /// Local clock (µs) at which the packet was received.
    pub arrival: u64,
}

/// What the first frame produced by `read` was.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReadInfo {
    /// Metadata of the packet the first frame came from, when it was real
    /// audio (not concealment).
    pub meta: Option<PacketMeta>,
    /// Position of that frame inside its packet.
    pub frame_offset: u32,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counters {
    pub received: u32,
    pub lost: u32,
    pub late: u32,
    /// Times the buffer ran dry.
    pub underruns: u32,
    pub dropped_frames: u32,
    pub inserted_frames: u32,
    pub resets: u32,
    /// Network spikes: packets more than 15 ms later than the best case
    /// (counted once per spike).
    pub spikes: u32,
    /// Largest delay excess seen since the last `take_max_excess` (µs).
    pub max_excess_us: u32,
}

const SPIKE_US: i64 = 15_000;

pub struct JitterBuffer {
    cfg: JitterConfig,
    fpp: i64,
    data: Vec<i16>,
    seqs: Vec<i64>,
    meta: Vec<PacketMeta>,

    started: bool,
    has_seq: bool,
    last_ext: i64,
    first_ext: i64,
    read_pos: i64,
    newest_end: i64,
    last_missing: i64,

    margin: i64,
    window_frames: i64,
    window_acc: i64,
    /// Smallest arrival slack seen in the window (frames).
    window_min: i64,
    /// Local time of the last read, for interpolating the play cursor.
    t_last: Option<u64>,
    anchor: Option<(i64, u64)>,
    window_bad: bool,
    quiet_frames: i64,
    /// Extra margin after underruns (frames).
    guard: i64,
    in_spike: bool,
    /// Local time of the last packet, and until when its followers are
    /// left out of the statistics (see `note_delay`).
    last_arrival: Option<u64>,
    settle_until: u64,
    /// Network delay statistics, in two rotating 5 s segments.
    seg_start: Option<u64>,
    delay_min: [i64; 2],
    hist: [[u16; HIST_BINS]; 2],
    pending: i64,
    /// Fractional part of the read position (Q16).
    frac: u32,
    /// Accumulated rate correction (Q16 frames) not yet counted in `pending`.
    slip: i64,
    dry_frames: i64,
    in_dry: bool,

    last_out: [i32; MAX_CHANNELS],
    conceal_gain: i32,
    fade_in: i32,

    pub counters: Counters,
}

const FADE_IN: i32 = 64;
const Q15: i32 = 1 << 15;
const ONE: u32 = 1 << 16;
const HIST_BINS: usize = 256;
const HIST_BIN_US: i64 = 250;
const SEGMENT_US: u64 = 5_000_000;
/// No packet for this long: the link was cut. The packets of the next
/// moment do not count as jitter.
const CUT_US: u64 = 100_000;
const SETTLE_US: u64 = 200_000;
/// Queued audio beyond the margin that is dropped at once instead of
/// being played faster.
const BACKLOG_US: i64 = 20_000;
/// Rate corrections (Q16 per frame): 0.4 % normally, 1 % for a large excess.
const SLEW_SMALL: u32 = 262;
const SLEW_LARGE: u32 = 655;

impl JitterBuffer {
    pub fn new(cfg: JitterConfig) -> Self {
        assert!(cfg.channels >= 1 && cfg.channels <= MAX_CHANNELS);
        assert!(cfg.frames_per_packet >= 1 && cfg.slots >= 4);
        let fpp = cfg.frames_per_packet as i64;
        JitterBuffer {
            cfg,
            fpp,
            data: vec![0; cfg.slots * cfg.frames_per_packet * cfg.channels],
            seqs: vec![-1; cfg.slots],
            meta: vec![PacketMeta::default(); cfg.slots],
            started: false,
            has_seq: false,
            last_ext: 0,
            first_ext: 0,
            read_pos: 0,
            newest_end: 0,
            last_missing: -1,
            margin: cfg.min_margin_frames as i64,
            window_frames: (cfg.sample_rate / 4) as i64,
            window_acc: 0,
            window_min: i64::MAX,
            t_last: None,
            anchor: None,
            window_bad: false,
            quiet_frames: 0,
            guard: 0,
            in_spike: false,
            last_arrival: None,
            settle_until: 0,
            seg_start: None,
            delay_min: [i64::MAX; 2],
            hist: [[0; HIST_BINS]; 2],
            pending: 0,
            frac: 0,
            slip: 0,
            dry_frames: 0,
            in_dry: false,
            last_out: [0; MAX_CHANNELS],
            conceal_gain: 0,
            fade_in: 0,
            counters: Counters::default(),
        }
    }

    pub fn config(&self) -> &JitterConfig {
        &self.cfg
    }

    pub fn is_started(&self) -> bool {
        self.started
    }

    /// Frames queued ahead of the read position.
    pub fn fill_frames(&self) -> i64 {
        if self.started {
            (self.newest_end - self.read_pos).max(0)
        } else {
            0
        }
    }

    pub fn margin_frames(&self) -> i64 {
        self.margin
    }

    /// Forgets the stream (keeps the learned margin and the counters).
    pub fn reset(&mut self) {
        self.started = false;
        self.has_seq = false;
        self.seqs.iter_mut().for_each(|s| *s = -1);
        self.pending = 0;
        self.window_acc = 0;
        self.window_min = i64::MAX;
        self.t_last = None;
        self.anchor = None;
        self.seg_start = None;
        self.delay_min = [i64::MAX; 2];
        self.in_dry = false;
        self.dry_frames = 0;
        self.last_missing = -1;
        self.counters.resets += 1;
    }

    /// Stores one packet. `payload` is little-endian interleaved i16 with
    /// exactly `frames_per_packet * channels` samples.
    pub fn insert(&mut self, seq: u32, meta: PacketMeta, payload: &[u8]) {
        let ch = self.cfg.channels;
        let fpp = self.cfg.frames_per_packet;
        if payload.len() != fpp * ch * 2 {
            return;
        }
        let mut ext = if self.has_seq {
            self.last_ext + (seq.wrapping_sub(self.last_ext as u32) as i32) as i64
        } else {
            seq as i64
        };
        // Sender restarted or jumped far away: start over.
        if self.has_seq && (ext - self.last_ext).abs() > (self.cfg.slots as i64) * 2 {
            self.reset();
            ext = seq as i64;
        }
        if !self.has_seq || ext > self.last_ext {
            self.last_ext = ext;
            self.has_seq = true;
        }
        self.counters.received = self.counters.received.wrapping_add(1);

        let start = ext * self.fpp;
        if self.started {
            if start + self.fpp <= self.read_pos {
                self.counters.late += 1;
                self.counters.lost = self.counters.lost.saturating_sub(1);
                self.window_bad = true;
                return;
            }
            if start >= self.read_pos + (self.cfg.slots as i64 - 1) * self.fpp {
                // Would overwrite audio not played yet: we fell far behind.
                self.reset();
                return self.insert(seq, meta, payload);
            }
            if start < self.read_pos {
                // Partly too late: what is left of it will still be played.
                self.counters.late += 1;
                self.counters.lost = self.counters.lost.saturating_sub(1);
                self.window_bad = true;
            }
        }

        if let (true, Some(t)) = (self.started, self.t_last) {
            // How early did it arrive? Compare with the play cursor
            // interpolated to the arrival time (continuous, so a slowly
            // sliding phase between sender and receiver is visible).
            let cursor = self.read_pos + self.us_to_frames(meta.arrival as i64 - t as i64);
            let excess = self.note_delay(&meta);
            self.window_min = self.window_min.min(start - cursor + self.us_to_frames(excess));
        }

        let slot = ext.rem_euclid(self.cfg.slots as i64) as usize;
        self.seqs[slot] = ext;
        self.meta[slot] = meta;
        let dst = &mut self.data[slot * fpp * ch..(slot + 1) * fpp * ch];
        for (d, c) in dst.iter_mut().zip(payload.chunks_exact(2)) {
            *d = i16::from_le_bytes([c[0], c[1]]);
        }
        self.newest_end = self.newest_end.max(start + self.fpp);

        if !self.started {
            self.started = true;
            self.first_ext = ext;
            self.newest_end = start + self.fpp;
            // Leave `margin` frames of headroom before the first packet.
            self.read_pos = start - self.margin;
            self.anchor = Some((start, meta.arrival));
            self.window_min = i64::MAX;
            self.window_acc = 0;
            self.pending = 0;
        }
    }

    /// Records the packet's delay; returns its excess over the smallest
    /// recent delay (µs).
    fn note_delay(&mut self, meta: &PacketMeta) -> i64 {
        let d = meta.arrival as i64 - meta.capture_ts as i64;
        let seg = *self.seg_start.get_or_insert(meta.arrival);
        if meta.arrival.saturating_sub(seg) >= SEGMENT_US {
            self.seg_start = Some(meta.arrival);
            self.delay_min[1] = self.delay_min[0];
            self.delay_min[0] = i64::MAX;
            self.hist[1] = self.hist[0];
            self.hist[0] = [0; HIST_BINS];
        }
        self.delay_min[0] = self.delay_min[0].min(d);
        let base = self.delay_min[0].min(self.delay_min[1]);
        let excess = (d - base).max(0);
        if excess > SPIKE_US {
            if !self.in_spike {
                self.in_spike = true;
                self.counters.spikes += 1;
            }
        } else {
            self.in_spike = false;
        }
        self.counters.max_excess_us = self.counters.max_excess_us.max(excess.min(u32::MAX as i64) as u32);
        // The link was cut (a move to another access point) and what was
        // waiting comes at once: that says nothing about the packets to
        // come, and counting it kept 40 ms of delay for 10-15 s.
        if self.last_arrival.is_some_and(|t| meta.arrival.saturating_sub(t) >= CUT_US) {
            self.settle_until = meta.arrival + SETTLE_US;
        }
        self.last_arrival = Some(meta.arrival);
        if meta.arrival < self.settle_until {
            return excess;
        }
        let bin = ((excess / HIST_BIN_US) as usize).min(HIST_BINS - 1);
        self.hist[0][bin] = self.hist[0][bin].saturating_add(1);
        excess
    }

    /// 99th percentile of the recent delay excess, in frames (0 if unknown).
    fn jitter_p99_frames(&self) -> i64 {
        let total: u32 = (0..HIST_BINS).map(|b| self.hist[0][b] as u32 + self.hist[1][b] as u32).sum();
        if total < 100 {
            return 0;
        }
        let allowed = total * (1000 - self.cfg.coverage_permille.min(1000)) / 1000;
        let mut above = 0u32;
        for b in (0..HIST_BINS).rev() {
            above += self.hist[0][b] as u32 + self.hist[1][b] as u32;
            if above > allowed {
                return self.us_to_frames((b as i64 + 1) * HIST_BIN_US);
            }
        }
        0
    }

    /// Index in `data` of frame `pos`, when its packet is present.
    #[inline]
    fn frame_base(&self, pos: i64) -> Option<usize> {
        let ext = pos.div_euclid(self.fpp);
        let slot = ext.rem_euclid(self.cfg.slots as i64) as usize;
        (self.seqs[slot] == ext).then(|| (slot * self.cfg.frames_per_packet + (pos - ext * self.fpp) as usize) * self.cfg.channels)
    }

    fn us_to_frames(&self, us: i64) -> i64 {
        us * self.cfg.sample_rate as i64 / 1_000_000
    }

    /// Produces `frames` frames into `out` (interleaved, `channels` wide).
    /// `now` is the local clock (µs), same base as `PacketMeta::arrival`.
    pub fn read(&mut self, out: &mut [i16], frames: usize, now: u64) -> ReadInfo {
        let ch = self.cfg.channels;
        debug_assert!(out.len() >= frames * ch);
        let mut info = ReadInfo::default();
        if !self.started {
            out[..frames * ch].iter_mut().for_each(|s| *s = 0);
            self.decay_last_out();
            return info;
        }

        if let Some((start, arrival)) = self.anchor.take() {
            // First read of a new stream: place the cursor so that the first
            // packet had exactly `margin` frames of slack when it arrived.
            let elapsed = self.us_to_frames(now as i64 - arrival as i64).max(0);
            self.read_pos = (start - self.margin - frames as i64 + elapsed).min(start);
        }

        // Drift / size correction: play a little faster or slower.
        let slew = if self.pending.abs() > 2 * self.fpp { SLEW_LARGE } else { SLEW_SMALL };
        let step: u32 = if self.pending > 0 && self.newest_end - self.read_pos > frames as i64 + 2 {
            ONE + slew
        } else if self.pending < 0 {
            ONE - slew
        } else {
            ONE
        };
        let adj = step as i64 - ONE as i64;

        let mut i = 0usize;
        let mut info_done = false;
        while i < frames {
            if self.read_pos >= self.newest_end {
                // Dry: wait for the stream instead of skipping ahead.
                if !self.in_dry {
                    self.in_dry = true;
                    self.counters.underruns += 1;
                    self.window_bad = true;
                }
                let n = frames - i;
                self.conceal(&mut out[i * ch..frames * ch], n);
                self.dry_frames += n as i64;
                break;
            }
            self.in_dry = false;
            self.dry_frames = 0;
            let ext = self.read_pos.div_euclid(self.fpp);
            match self.frame_base(self.read_pos) {
                Some(base) => {
                    if !info_done {
                        let slot = ext.rem_euclid(self.cfg.slots as i64) as usize;
                        info = ReadInfo { meta: Some(self.meta[slot]), frame_offset: (self.read_pos - ext * self.fpp) as u32 };
                    }
                    let next = if self.frac != 0 { self.frame_base(self.read_pos + 1) } else { None };
                    for c in 0..ch {
                        let a = self.data[base + c] as i32;
                        let mut v = match next {
                            Some(nb) => a + (((self.data[nb + c] as i32 - a) as i64 * self.frac as i64) >> 16) as i32,
                            None => a,
                        };
                        if self.fade_in > 0 {
                            let w = FADE_IN - self.fade_in;
                            let concealed = self.last_out[c] * self.conceal_gain / Q15;
                            v = (v * w + concealed * self.fade_in) / FADE_IN;
                        }
                        out[i * ch + c] = clamp16(v);
                        self.last_out[c] = out[i * ch + c] as i32;
                    }
                    if self.fade_in > 0 {
                        self.fade_in -= 1;
                        self.conceal_gain = self.conceal_gain * 31 / 32;
                    } else {
                        self.conceal_gain = Q15;
                    }
                }
                None if ext < self.first_ext => {
                    // Headroom before the first packet: plain silence.
                    out[i * ch..(i + 1) * ch].iter_mut().for_each(|s| *s = 0);
                }
                None => {
                    if ext != self.last_missing {
                        self.last_missing = ext;
                        self.counters.lost += 1;
                    }
                    self.conceal(&mut out[i * ch..(i + 1) * ch], 1);
                }
            }
            info_done = true;
            // Advance by `step` (1 ± slew) frames.
            let pos = self.frac + step;
            self.read_pos += (pos >> 16) as i64;
            self.frac = pos & (ONE - 1);
            if adj != 0 {
                self.slip += adj;
                if self.slip >= ONE as i64 {
                    self.slip -= ONE as i64;
                    self.pending -= 1;
                    self.counters.dropped_frames += 1;
                } else if self.slip <= -(ONE as i64) {
                    self.slip += ONE as i64;
                    self.pending += 1;
                    self.counters.inserted_frames += 1;
                }
            }
            i += 1;
        }

        // A long silence from the sender: drop the stream so that it starts
        // fresh (with a small buffer) when audio comes back.
        if self.dry_frames > (self.cfg.sample_rate / 5) as i64 {
            self.reset();
            self.counters.underruns = self.counters.underruns.saturating_sub(1);
            return info;
        }

        self.t_last = Some(now);
        self.control(frames as i64);
        info
    }

    fn control(&mut self, frames: i64) {
        self.window_acc += frames;
        if self.window_acc < self.window_frames {
            return;
        }
        let max = self.cfg.max_margin_frames as i64;
        let min = self.cfg.min_margin_frames as i64;
        // The guard only absorbs bursts of underruns: it is capped at 10 ms
        // and decays as fast as it grows, so rare spikes (already outside the
        // p99) cost a short concealed gap instead of a permanent delay.
        let step = (self.fpp / 2).max(24);
        if self.window_bad {
            self.guard = (self.guard + step).min(self.us_to_frames(10_000));
            self.quiet_frames = 0;
        } else {
            self.quiet_frames += self.window_acc;
            if self.quiet_frames >= self.cfg.sample_rate as i64 {
                self.guard = (self.guard - step).max(0);
                self.quiet_frames = 0;
            }
        }
        self.margin = (min + self.jitter_p99_frames() + self.guard).clamp(min, max);
        if self.window_min == i64::MAX {
            // No packet in this window: nothing to measure.
            self.pending = 0;
        } else {
            let err = self.window_min - self.margin;
            let deadband = (self.fpp / 8).max(2);
            if err > self.us_to_frames(BACKLOG_US) {
                // A backlog (the network stalled, then delivered everything
                // at once): playing 1 % faster would take ten seconds per
                // 100 ms. Drop it in one go; the stall was already heard.
                self.read_pos += err;
                self.frac = 0;
                self.fade_in = FADE_IN;
                self.counters.dropped_frames = self.counters.dropped_frames.wrapping_add(err as u32);
                self.pending = 0;
            } else {
                self.pending = if err > deadband || err < 0 { err } else { 0 };
            }
        }
        self.window_acc = 0;
        self.window_min = i64::MAX;
        self.window_bad = false;
    }

    fn conceal(&mut self, out: &mut [i16], frames: usize) {
        let ch = self.cfg.channels;
        for f in 0..frames {
            for c in 0..ch {
                out[f * ch + c] = clamp16(self.last_out[c] * self.conceal_gain / Q15);
            }
            self.conceal_gain = self.conceal_gain * 31 / 32;
        }
        self.fade_in = FADE_IN;
    }

    fn decay_last_out(&mut self) {
        self.conceal_gain = 0;
        self.last_out = [0; MAX_CHANNELS];
    }
}

#[inline]
fn clamp16(v: i32) -> i16 {
    v.clamp(i16::MIN as i32, i16::MAX as i32) as i16
}

#[cfg(test)]
mod tests {
    use super::*;

    const FPP: usize = 120;

    fn cfg() -> JitterConfig {
        JitterConfig::new(1, FPP, 48_000, 1_000)
    }

    fn packet(seq: u32) -> Vec<u8> {
        // Ramp encoding the absolute frame index so that tests can check order.
        (0..FPP)
            .flat_map(|f| (((seq as usize * FPP + f) % 30_000) as i16).to_le_bytes())
            .collect()
    }

    fn meta(seq: u32) -> PacketMeta {
        PacketMeta { capture_ts: seq as u64 * 2500, send_offset_us: 2500, arrival: 0 }
    }

    /// A cut of 180 ms (a move between two access points) whose packets
    /// then come all at once must not leave a long delay behind.
    #[test]
    fn a_cut_does_not_raise_the_margin() {
        let mut jb = JitterBuffer::new(cfg());
        let mut out = vec![0i16; FPP];
        let mut most = 0;
        for i in 0..2400u32 {
            let t = i as u64 * 2500;
            let mut put = |seq: u32| jb.insert(seq, PacketMeta { arrival: t + 100, ..meta(seq) }, &packet(seq));
            match i {
                1200..=1271 => {}
                1272 => (1200..=1272).for_each(&mut put),
                _ => put(i),
            }
            jb.read(&mut out, FPP, t + 1000);
            if i > 1700 {
                most = most.max(jb.margin_frames());
            }
        }
        // Under 5 ms; 40 ms when the burst was counted as jitter.
        assert!(most < 240, "margin {most}");
    }

    #[test]
    fn plays_in_order_after_initial_margin() {
        let mut jb = JitterBuffer::new(cfg());
        let mut out = vec![0i16; FPP];
        jb.insert(10, meta(10), &packet(10));
        jb.insert(11, meta(11), &packet(11));
        // The first packet is scheduled to have 48 frames (1 ms) of slack
        // before the read that needs it: one read of headroom, then the
        // packet starts 48 frames into the second read.
        let info = jb.read(&mut out, FPP, 0);
        assert_eq!(info.meta, None);
        assert!(out.iter().all(|&v| v == 0));
        let info = jb.read(&mut out, FPP, 0);
        assert_eq!(info.meta, None);
        assert_eq!(out[48], (10 * FPP) as i16);
        let info = jb.read(&mut out, FPP, 0);
        assert_eq!(info.meta.unwrap().capture_ts, 10 * 2500);
        assert_eq!(info.frame_offset, 72);
        assert_eq!(jb.counters.lost, 0);
    }

    #[test]
    fn steady_stream_converges_to_margin_and_never_underruns() {
        let mut jb = JitterBuffer::new(cfg());
        let mut out = vec![0i16; FPP];
        // Sender a bit ahead: two packets queued at start.
        jb.insert(0, meta(0), &packet(0));
        jb.insert(1, meta(1), &packet(1));
        jb.insert(2, meta(2), &packet(2));
        for s in 3..2000u32 {
            jb.insert(s, meta(s), &packet(s));
            jb.read(&mut out, FPP, 0);
        }
        assert_eq!(jb.counters.underruns, 0);
        assert_eq!(jb.counters.lost, 0);
        // Buffer shrank from ~3 packets to about the margin.
        let excess = jb.fill_frames() - jb.margin_frames();
        assert!(excess.abs() <= 20, "fill {} margin {}", jb.fill_frames(), jb.margin_frames());
    }

    /// Event simulation: the reader consumes one packet worth every 2500 µs of
    /// local time; the sender emits one packet every `2500 / ratio` µs.
    fn simulate(ratio: f64, seconds: u64) -> JitterBuffer {
        let mut jb = JitterBuffer::new(cfg());
        let mut out = vec![0i16; FPP];
        let period = 2500.0;
        let send_period = period / ratio;
        let mut next_send = 0.0f64;
        let mut next_read = 1300.0f64; // arbitrary phase
        let mut seq = 0u32;
        let end = seconds as f64 * 1e6;
        while next_read < end {
            if next_send <= next_read {
                let m = PacketMeta { arrival: next_send as u64, ..meta(seq) };
                jb.insert(seq, m, &packet(seq));
                seq = seq.wrapping_add(1);
                next_send += send_period;
            } else {
                jb.read(&mut out, FPP, next_read as u64);
                next_read += period;
            }
        }
        jb
    }

    /// Drift correction must not create clicks: a 440 Hz sine read with a
    /// 500 ppm clock difference keeps sample-to-sample steps close to the
    /// sine's own slope (dropping a whole sample would double it).
    #[test]
    fn drift_correction_is_smooth() {
        for ratio in [1.0005f64, 0.9995] {
            let mut jb = JitterBuffer::new(cfg());
            let mut out = vec![0i16; FPP];
            let sine = |seq: u32| -> Vec<u8> {
                (0..FPP)
                    .flat_map(|f| {
                        let t = (seq as usize * FPP + f) as f64 / 48_000.0;
                        (((t * 440.0 * std::f64::consts::TAU).sin() * 10_000.0) as i16).to_le_bytes()
                    })
                    .collect()
            };
            let (period, send_period) = (2500.0, 2500.0 / ratio);
            let (mut next_send, mut next_read, mut seq) = (0.0f64, 1300.0f64, 0u32);
            let mut prev: Option<i16> = None;
            let mut max_step = 0i32;
            while next_read < 20e6 {
                if next_send <= next_read {
                    let m = PacketMeta { arrival: next_send as u64, ..meta(seq) };
                    jb.insert(seq, m, &sine(seq));
                    seq += 1;
                    next_send += send_period;
                } else {
                    jb.read(&mut out, FPP, next_read as u64);
                    next_read += period;
                    if next_read > 3e6 {
                        for &v in &out {
                            if let Some(p) = prev {
                                max_step = max_step.max((v as i32 - p as i32).abs());
                            }
                            prev = Some(v);
                        }
                    } else {
                        prev = out.last().copied();
                    }
                }
            }
            // Slope of the sine: 10000 * 2π * 440 / 48000 ≈ 576 per sample.
            assert!(max_step < 640, "ratio {ratio}: max step {max_step}, {:?}", jb.counters);
            assert_eq!(jb.counters.underruns, 0, "{:?}", jb.counters);
            assert!(jb.counters.dropped_frames + jb.counters.inserted_frames > 100, "{:?}", jb.counters);
        }
    }

    /// Windows hands audio in 10 ms blocks: packets leave in clumps of 4,
    /// plus one 25 ms network spike every 3 s. The margin must follow the
    /// measured jitter (about 7.5 ms + spikes) and not pile up.
    #[test]
    fn margin_follows_measured_jitter() {
        let mut jb = JitterBuffer::new(cfg());
        let mut out = vec![0i16; 96];
        let mut events: Vec<(u64, bool, u32)> = Vec::new();
        for seq in 0..(60_000_000u64 / 2500) as u32 {
            let cap = seq as u64 * 2500;
            // Sent when its 10 ms block is complete.
            let mut arrival = (cap / 10_000 + 1) * 10_000 + 300;
            if cap % 3_000_000 < 10_000 {
                arrival += 25_000;
            }
            events.push((arrival, true, seq));
        }
        let mut t = 1000u64;
        while t < 60_000_000 {
            events.push((t, false, 0));
            t += 2000;
        }
        events.sort_by_key(|e| (e.0, !e.1));
        let mut margins = Vec::new();
        for (time, is_packet, seq) in events {
            if is_packet {
                let m = PacketMeta { capture_ts: seq as u64 * 2500, send_offset_us: 0, arrival: time };
                jb.insert(seq, m, &packet(seq));
            } else {
                jb.read(&mut out, 96, time);
                if time % 1_000_000 < 2000 {
                    margins.push(jb.margin_frames());
                }
            }
        }
        let last = *margins.last().unwrap();
        // 7.5 ms clump spread + 1 ms minimum = 408 frames; spikes are rare
        // (1 %) so they barely count. Allow up to ~13 ms.
        assert!(last < 13 * 48, "margin {last} frames, history {margins:?}");
        assert!(last > 7 * 48, "margin {last}");
    }

    #[test]
    fn compensates_fast_sender_drift() {
        // Sender sound card 500 ppm fast (much worse than real hardware).
        let jb = simulate(1.0005, 60);
        // 60 s * 48000 * 0.0005 = 1440 surplus frames must be dropped.
        assert!(jb.counters.dropped_frames >= 1200, "{:?}", jb.counters);
        assert!(jb.fill_frames() < 2 * FPP as i64, "fill {}", jb.fill_frames());
        assert_eq!(jb.counters.underruns, 0, "{:?}", jb.counters);
    }

    #[test]
    fn compensates_slow_sender_drift() {
        let jb = simulate(0.9995, 60);
        assert!(jb.counters.inserted_frames >= 1200, "{:?}", jb.counters);
        assert!(jb.counters.underruns <= 1, "{:?}", jb.counters);
        assert_eq!(jb.counters.lost, 0);
    }

    #[test]
    fn lost_packet_is_concealed_and_counted() {
        let mut jb = JitterBuffer::new(cfg());
        let mut out = vec![0i16; FPP];
        for s in 0..4 {
            jb.insert(s, meta(s), &packet(s));
        }
        jb.insert(5, meta(5), &packet(5));
        jb.insert(6, meta(6), &packet(6));
        for _ in 0..6 {
            jb.read(&mut out, FPP, 0);
        }
        assert_eq!(jb.counters.lost, 1);
        // Arriving now is too late.
        jb.insert(4, meta(4), &packet(4));
        assert_eq!(jb.counters.late, 1);
        assert_eq!(jb.counters.lost, 0);
    }

    #[test]
    fn dry_buffer_waits_and_grows_margin() {
        let mut jb = JitterBuffer::new(cfg());
        let mut out = vec![0i16; FPP];
        let m0 = jb.margin_frames();
        jb.insert(0, meta(0), &packet(0));
        for _ in 0..3 {
            jb.read(&mut out, FPP, 0);
        }
        assert_eq!(jb.counters.underruns, 1);
        // Late packet arrives after the dry spell: played, not lost.
        jb.insert(1, meta(1), &packet(1));
        jb.read(&mut out, FPP, 0);
        assert_eq!(jb.counters.lost, 0);
        for s in 2..200 {
            jb.insert(s, meta(s), &packet(s));
            jb.read(&mut out, FPP, 0);
        }
        assert!(jb.margin_frames() > m0);
    }

    #[test]
    fn sequence_wraparound() {
        let mut jb = JitterBuffer::new(cfg());
        let mut out = vec![0i16; FPP];
        let mut s = u32::MAX - 5;
        for _ in 0..50 {
            jb.insert(s, meta(s), &packet(s));
            jb.read(&mut out, FPP, 0);
            s = s.wrapping_add(1);
        }
        assert_eq!(jb.counters.lost, 0);
        assert_eq!(jb.counters.resets, 0);
    }

    #[test]
    fn sender_restart_resets() {
        let mut jb = JitterBuffer::new(cfg());
        let mut out = vec![0i16; FPP];
        for s in 1000..1010 {
            jb.insert(s, meta(s), &packet(s));
            jb.read(&mut out, FPP, 0);
        }
        jb.insert(0, meta(0), &packet(0));
        assert_eq!(jb.counters.resets, 1);
        jb.read(&mut out, FPP, 0);
        assert!(jb.is_started());
    }

    #[test]
    fn long_silence_stops_stream() {
        let mut jb = JitterBuffer::new(cfg());
        let mut out = vec![0i16; FPP];
        jb.insert(0, meta(0), &packet(0));
        for _ in 0..200 {
            jb.read(&mut out, FPP, 0);
        }
        assert!(!jb.is_started());
        assert!(out.iter().all(|&v| v == 0));
    }

    #[test]
    fn odd_read_sizes() {
        let mut jb = JitterBuffer::new(JitterConfig::new(3, FPP, 48_000, 1_000));
        let mut out = vec![0i16; 3 * 64];
        let pk: Vec<u8> = (0..FPP * 3).flat_map(|i| (i as i16).to_le_bytes()).collect();
        for s in 0..400u32 {
            jb.insert(s, meta(s), &pk);
            // 120 frames per packet consumed as 64 + 56.
            jb.read(&mut out, 64, 0);
            jb.read(&mut out, 56, 0);
        }
        assert_eq!(jb.counters.lost, 0);
        assert_eq!(jb.counters.underruns, 0);
    }
}
