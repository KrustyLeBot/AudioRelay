//! Compressed audio for weak Wi-Fi links.
//!
//! Uncompressed, the stream is 400 packets of ~750 bytes per second each
//! way. Far from the access point Wi-Fi falls back to its slowest rates and
//! that no longer fits in the air time. In that case the sender switches to
//! Opus (CELT, 2.5 ms look-ahead) and to one packet per 10 ms: about 15
//! times fewer bytes and 4 times fewer packets, for ~10 ms more latency.
//!
//! Wire format of a compressed payload: for each stream, `u16` length then
//! that many Opus bytes. A PC → receiver packet has two streams (Game
//! stereo, Chat mono), a microphone packet has one (mono).

use crate::proto::{AudioHeader, Codec, Stats, LINK_WIFI};
use unsafe_libopus as opus;

/// First build whose receivers understand compressed packets.
pub const SINCE_BUILD: u32 = 50;
/// Duration of a compressed packet (µs).
pub const PACKET_US: u32 = 10_000;
/// Opus look-ahead (µs): decoded sound is that much older than the header says.
pub const LOOKAHEAD_US: u32 = 2_500;
pub const GAME_BITRATE: i32 = 160_000;
pub const CHAT_BITRATE: i32 = 48_000;
pub const MIC_BITRATE: i32 = 48_000;
/// Largest compressed stream we accept in one packet.
const MAX_STREAM: usize = 700;
/// Largest frame count of a compressed packet (10 ms at 48 kHz).
pub const MAX_FRAMES: usize = 480;

pub fn rate_supported(rate: u32) -> bool {
    matches!(rate, 8_000 | 12_000 | 16_000 | 24_000 | 48_000)
}

pub struct Encoder {
    st: *mut opus::OpusEncoder,
    channels: usize,
}

// The state is only reached through `&mut self`.
unsafe impl Send for Encoder {}

impl Encoder {
    pub fn new(rate: u32, channels: usize, bitrate: i32) -> Option<Encoder> {
        if !rate_supported(rate) || !(1..=2).contains(&channels) {
            return None;
        }
        let mut err = 0;
        let st = unsafe { opus::opus_encoder_create(rate as i32, channels as i32, opus::OPUS_APPLICATION_RESTRICTED_LOWDELAY, &mut err) };
        if st.is_null() || err != opus::OPUS_OK {
            return None;
        }
        unsafe {
            opus::opus_encoder_ctl!(st, opus::OPUS_SET_BITRATE_REQUEST, bitrate);
            // Constant size: the air time per packet stays predictable.
            opus::opus_encoder_ctl!(st, opus::OPUS_SET_VBR_REQUEST, 0);
            opus::opus_encoder_ctl!(st, opus::OPUS_SET_COMPLEXITY_REQUEST, 5);
        }
        Some(Encoder { st, channels })
    }

    pub fn reset(&mut self) {
        unsafe {
            opus::opus_encoder_ctl_impl(self.st, opus::OPUS_RESET_STATE, opus::varargs::VarArgs::new(Vec::new()));
        }
    }

    /// Encodes `pcm` (interleaved; 2.5, 5 or 10 ms long) and appends
    /// `u16 length + bytes` at `out[at..]`. Returns the new end, or `None`.
    pub fn append(&mut self, pcm: &[i16], out: &mut [u8], at: usize) -> Option<usize> {
        let frames = pcm.len() / self.channels;
        if out.len() < at + 2 {
            return None;
        }
        let room = (out.len() - at - 2).min(MAX_STREAM);
        let n = unsafe { opus::opus_encode(self.st, pcm.as_ptr(), frames as i32, out[at + 2..].as_mut_ptr(), room as i32) };
        if n <= 0 {
            return None;
        }
        out[at..at + 2].copy_from_slice(&(n as u16).to_le_bytes());
        Some(at + 2 + n as usize)
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe { opus::opus_encoder_destroy(self.st) }
    }
}

pub struct Decoder {
    st: *mut opus::OpusDecoder,
    channels: usize,
    rate: u32,
}

unsafe impl Send for Decoder {}

impl Decoder {
    pub fn new(rate: u32, channels: usize) -> Option<Decoder> {
        if !rate_supported(rate) || !(1..=2).contains(&channels) {
            return None;
        }
        let mut err = 0;
        let st = unsafe { opus::opus_decoder_create(rate as i32, channels as i32, &mut err) };
        if st.is_null() || err != opus::OPUS_OK {
            return None;
        }
        Some(Decoder { st, channels, rate })
    }

    /// Decodes one stream into `out` (`frames * channels` samples).
    /// `data = None` conceals a lost packet.
    pub fn decode(&mut self, data: Option<&[u8]>, out: &mut [i16], frames: usize) -> bool {
        if out.len() < frames * self.channels {
            return false;
        }
        let (p, len) = match data {
            Some(d) => (d.as_ptr(), d.len() as i32),
            None => (std::ptr::null(), 0),
        };
        let n = unsafe { opus::opus_decode(self.st, p, len, out.as_mut_ptr(), frames as i32, 0) };
        n == frames as i32
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        unsafe { opus::opus_decoder_destroy(self.st) }
    }
}

/// Receiving side: turns any audio packet into plain 16-bit packets of
/// `slot_frames` frames, the only thing the jitter buffer knows.
pub struct Unpacker {
    channels: usize,
    decoders: Vec<Decoder>,
    /// Channels of each stream, in wire order.
    layout: &'static [usize],
    next_seq: Option<u32>,
    part: Vec<i16>,
    pcm: Vec<i16>,
    bytes: Vec<u8>,
    /// Compressed packets decoded so far.
    pub compressed: u32,
}

/// One plain packet handed to the jitter buffer.
pub struct Plain<'a> {
    pub seq: u32,
    pub capture_ts: u64,
    pub send_offset_us: i16,
    /// Little-endian interleaved samples.
    pub payload: &'a [u8],
}

impl Unpacker {
    /// PC → receiver stream: Game stereo + Chat mono, 3 channels out.
    pub fn upstream() -> Unpacker {
        Unpacker::with(&[2, 1])
    }

    /// Microphone stream: mono.
    pub fn mic() -> Unpacker {
        Unpacker::with(&[1])
    }

    fn with(layout: &'static [usize]) -> Unpacker {
        let channels = layout.iter().sum();
        Unpacker {
            channels,
            decoders: Vec::new(),
            layout,
            next_seq: None,
            part: vec![0; MAX_FRAMES * 2],
            pcm: vec![0; MAX_FRAMES * channels],
            bytes: vec![0; MAX_FRAMES * channels * 2],
            compressed: 0,
        }
    }

    /// Calls `sink` once per plain packet of `slot_frames` frames found in
    /// the packet. Returns false when the packet is not usable.
    pub fn unpack(&mut self, h: &AudioHeader, payload: &[u8], slot_frames: usize, mut sink: impl FnMut(Plain)) -> bool {
        let frames = h.frames as usize;
        if h.channels as usize != self.channels || slot_frames == 0 {
            return false;
        }
        if h.codec == Codec::Pcm16 as u8 {
            if frames != slot_frames {
                return false;
            }
            self.next_seq = None;
            sink(Plain { seq: h.seq, capture_ts: h.capture_ts, send_offset_us: h.send_offset_us, payload });
            return true;
        }
        if h.codec != Codec::Opus as u8 || frames > MAX_FRAMES || frames % slot_frames != 0 {
            return false;
        }
        let slots = frames / slot_frames;
        if self.decoders.len() != self.layout.len() || self.decoders[0].rate != h.sample_rate {
            self.decoders.clear();
            for &ch in self.layout {
                match Decoder::new(h.sample_rate, ch) {
                    Some(d) => self.decoders.push(d),
                    None => {
                        self.decoders.clear();
                        return false;
                    }
                }
            }
            self.next_seq = None;
        }
        // A hole before this packet: let the decoders fade over it once.
        let lost = self.next_seq.is_some_and(|n| n != h.seq);
        self.next_seq = Some(h.seq.wrapping_add(slots as u32));
        let mut rest = payload;
        let mut first = 0;
        for (d, &ch) in self.decoders.iter_mut().zip(self.layout) {
            if rest.len() < 2 {
                return false;
            }
            let len = u16::from_le_bytes([rest[0], rest[1]]) as usize;
            if len == 0 || rest.len() < 2 + len {
                return false;
            }
            if lost {
                d.decode(None, &mut self.part, frames);
            }
            if !d.decode(Some(&rest[2..2 + len]), &mut self.part, frames) {
                return false;
            }
            rest = &rest[2 + len..];
            for f in 0..frames {
                for c in 0..ch {
                    self.pcm[f * self.channels + first + c] = self.part[f * ch + c];
                }
            }
            first += ch;
        }
        self.compressed = self.compressed.wrapping_add(1);
        let slot_us = slot_frames as i64 * 1_000_000 / h.sample_rate.max(1) as i64;
        let n = slot_frames * self.channels;
        for s in 0..slots {
            for (b, v) in self.bytes[..n * 2].chunks_exact_mut(2).zip(&self.pcm[s * n..(s + 1) * n]) {
                b.copy_from_slice(&v.to_le_bytes());
            }
            // The sound of slot `s` was captured `s` slots after the first
            // one, minus the look-ahead; all slots left at the same time.
            let shift = s as i64 * slot_us - LOOKAHEAD_US as i64;
            sink(Plain {
                seq: h.seq.wrapping_add(s as u32),
                capture_ts: (h.capture_ts as i64 + shift).max(0) as u64,
                send_offset_us: (h.send_offset_us as i64 - shift).clamp(i16::MIN as i64, i16::MAX as i64) as i16,
                payload: &self.bytes[..n * 2],
            });
        }
        true
    }
}

/// What the user asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Mode {
    /// Compress only while the link is weak.
    Auto = 0,
    Always = 1,
    Never = 2,
}

impl Mode {
    pub fn from_u8(v: u8) -> Mode {
        match v {
            1 => Mode::Always,
            2 => Mode::Never,
            _ => Mode::Auto,
        }
    }

    pub fn from_config(v: Option<&str>) -> Mode {
        match v.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("on" | "always" | "1") => Mode::Always,
            Some("off" | "never" | "0") => Mode::Never,
            _ => Mode::Auto,
        }
    }

    pub fn as_config(self) -> &'static str {
        match self {
            Mode::Auto => "auto",
            Mode::Always => "on",
            Mode::Never => "off",
        }
    }
}

const WEAK_DBM: i16 = -67;
const GOOD_DBM: i16 = -62;
const WEAK_JITTER_US: u32 = 60_000;
const GOOD_JITTER_US: u32 = 45_000;
/// Lost + late packets between two reports that mean trouble.
const WEAK_MISSED: u32 = 8;
/// The link must look good for this long before going back (µs).
const CALM_US: u64 = 20_000_000;

/// Decides from the receiver's reports whether to compress.
#[derive(Debug, Default)]
pub struct Adaptive {
    on: bool,
    missed: Option<u32>,
    good_since: Option<u64>,
}

impl Adaptive {
    pub fn is_on(&self) -> bool {
        self.on
    }

    pub fn reset(&mut self) {
        *self = Adaptive::default();
    }

    /// `now` in µs. Returns whether to compress.
    pub fn update(&mut self, s: &Stats, now: u64) -> bool {
        let missed = s.packets_lost.wrapping_add(s.packets_late);
        let delta = self.missed.map_or(0, |m| missed.saturating_sub(m));
        self.missed = Some(missed);
        let wifi = s.link == LINK_WIFI && s.wifi_dbm != 0;
        let weak = (wifi && s.wifi_dbm <= WEAK_DBM) || s.jitter_us >= WEAK_JITTER_US || delta >= WEAK_MISSED;
        let good = !(wifi && s.wifi_dbm <= GOOD_DBM) && s.jitter_us < GOOD_JITTER_US && delta == 0;
        if weak {
            self.on = true;
            self.good_since = None;
        } else if self.on && good {
            let since = *self.good_since.get_or_insert(now);
            if now.saturating_sub(since) >= CALM_US {
                self.on = false;
                self.good_since = None;
            }
        } else {
            self.good_since = None;
        }
        self.on
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(frames: usize, ch: usize, start: usize) -> Vec<i16> {
        let mut v = vec![0i16; frames * ch];
        for f in 0..frames {
            for c in 0..ch {
                let t = (start + f) as f32 / 48_000.0;
                v[f * ch + c] = ((t * (440.0 + 220.0 * c as f32) * std::f32::consts::TAU).sin() * 12_000.0) as i16;
            }
        }
        v
    }

    #[test]
    fn upstream_round_trip_keeps_the_sound() {
        let mut game = Encoder::new(48_000, 2, GAME_BITRATE).unwrap();
        let mut chat = Encoder::new(48_000, 1, CHAT_BITRATE).unwrap();
        let mut un = Unpacker::upstream();
        let mut got: Vec<i16> = Vec::new();
        let mut seqs = Vec::new();
        let mut sent: Vec<i16> = Vec::new();
        let mut buf = [0u8; 1400];
        for p in 0..50usize {
            let g = tone(480, 2, p * 480);
            let c = tone(480, 1, p * 480);
            for f in 0..480 {
                sent.extend_from_slice(&[g[2 * f], g[2 * f + 1], c[f]]);
            }
            let end = game.append(&g, &mut buf, 0).unwrap();
            let end = chat.append(&c, &mut buf, end).unwrap();
            assert!(end < 400, "packet of {end} bytes");
            let h = AudioHeader { seq: (p * 4) as u32, capture_ts: 1_000_000 + p as u64 * 10_000, send_offset_us: 10_000, codec: Codec::Opus as u8, channels: 3, frames: 480, sample_rate: 48_000 };
            assert!(un.unpack(&h, &buf[..end], 120, |pl| {
                seqs.push(pl.seq);
                assert_eq!(pl.payload.len(), 120 * 3 * 2);
                got.extend(pl.payload.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])));
                if pl.seq == 5 {
                    // Second slot of the second packet.
                    assert_eq!(pl.capture_ts, 1_010_000 + 2_500 - 2_500);
                    assert_eq!(pl.send_offset_us, 10_000);
                }
            }));
        }
        assert_eq!(seqs, (0..200).collect::<Vec<u32>>());
        // Compare after the look-ahead (120 frames), skipping the start.
        let (mut sig, mut err) = (0f64, 0f64);
        for f in 4_800..sent.len() / 3 - 120 {
            for c in 0..3 {
                let a = sent[f * 3 + c] as f64;
                let b = got[(f + 120) * 3 + c] as f64;
                sig += a * a;
                err += (a - b) * (a - b);
            }
        }
        let snr = 10.0 * (sig / err).log10();
        assert!(snr > 25.0, "snr {snr:.1} dB");
    }

    #[test]
    fn plain_packets_pass_through() {
        let mut un = Unpacker::mic();
        let h = AudioHeader { seq: 7, capture_ts: 5, send_offset_us: 3, codec: Codec::Pcm16 as u8, channels: 1, frames: 4, sample_rate: 16_000 };
        let payload = [1u8, 0, 2, 0, 3, 0, 4, 0];
        let mut n = 0;
        assert!(un.unpack(&h, &payload, 4, |p| {
            n += 1;
            assert_eq!((p.seq, p.capture_ts, p.send_offset_us, p.payload), (7, 5, 3, &payload[..]));
        }));
        assert_eq!(n, 1);
        assert!(!un.unpack(&h, &payload, 8, |_| panic!()));
    }

    #[test]
    fn broken_compressed_packets_are_refused() {
        let mut un = Unpacker::upstream();
        let h = AudioHeader { seq: 0, capture_ts: 0, send_offset_us: 0, codec: Codec::Opus as u8, channels: 3, frames: 480, sample_rate: 48_000 };
        assert!(!un.unpack(&h, &[], 120, |_| panic!()));
        assert!(!un.unpack(&h, &[200, 0, 1, 2, 3], 120, |_| panic!()));
        assert!(!un.unpack(&AudioHeader { frames: 500, ..h }, &[1, 0, 0], 120, |_| panic!()));
        assert!(!un.unpack(&AudioHeader { sample_rate: 44_100, ..h }, &[1, 0, 0], 120, |_| panic!()));
    }

    #[test]
    fn mic_round_trip_at_16_khz() {
        let mut enc = Encoder::new(16_000, 1, MIC_BITRATE).unwrap();
        let mut un = Unpacker::mic();
        let mut buf = [0u8; 400];
        let pcm = tone(160, 1, 0);
        let end = enc.append(&pcm, &mut buf, 0).unwrap();
        let h = AudioHeader { seq: 0, capture_ts: 100_000, send_offset_us: 0, codec: Codec::Opus as u8, channels: 1, frames: 160, sample_rate: 16_000 };
        let mut n = 0;
        assert!(un.unpack(&h, &buf[..end], 160, |p| {
            n += 1;
            assert_eq!(p.payload.len(), 320);
        }));
        assert_eq!(n, 1);
    }

    #[test]
    fn adaptive_switches_on_fast_and_off_slowly() {
        let mut a = Adaptive::default();
        let mut s = Stats { link: LINK_WIFI, wifi_dbm: -50, ..Default::default() };
        assert!(!a.update(&s, 0));
        s.wifi_dbm = -70;
        assert!(a.update(&s, 1_000_000));
        s.wifi_dbm = -64; // neither weak nor good
        assert!(a.update(&s, 2_000_000));
        s.wifi_dbm = -50;
        assert!(a.update(&s, 3_000_000));
        assert!(a.update(&s, 22_000_000));
        assert!(!a.update(&s, 23_000_000));
        // Losses alone switch it on, also on Ethernet.
        s.link = crate::proto::LINK_ETHERNET;
        s.packets_lost = 20;
        assert!(a.update(&s, 24_000_000));
    }
}
