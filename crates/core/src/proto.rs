//! Wire protocol shared by the Windows client and the Raspberry Pi server.
//!
//! Everything is little-endian and fits in a single UDP datagram. Every packet
//! starts with the same 8-byte header:
//!
//! ```text
//! 0      2        3     4          8
//! | "AR" | version | kind | session |
//! ```
//!
//! `session` is 0 until the handshake succeeds, then carries the id the Pi
//! assigned to the client. The `Reject` and `Beacon` layouts never change
//! between protocol versions so that a mismatch can always be reported.

pub const MAGIC: [u8; 2] = *b"AR";
/// Bump whenever the wire format changes in a non-compatible way.
pub const PROTOCOL_VERSION: u8 = 1;
/// UDP port of the Pi (audio, control and statistics).
pub const DEFAULT_PORT: u16 = 47800;
/// UDP port the Pi broadcasts its beacon to (fallback when mDNS is blocked).
pub const BEACON_PORT: u16 = 47801;
/// mDNS / DNS-SD service type announced by the Pi.
pub const SERVICE_TYPE: &str = "_audiorelay._udp.local.";
/// Sample rate of the PC → Pi stream.
pub const SAMPLE_RATE: u32 = 48_000;
/// Channels of the PC → Pi stream: Game left, Game right, Chat (mono).
pub const UPSTREAM_CHANNELS: usize = 3;
pub const HEADER_LEN: usize = 8;
/// Largest datagram we ever build or accept.
pub const MAX_PACKET: usize = 1472;
pub const NONCE_LEN: usize = 16;
pub const MAC_LEN: usize = 32;

/// IP TOS byte for DSCP EF (46 << 2): "voice" traffic, mapped to the
/// highest Wi-Fi access category (AC_VO) by WMM.
pub const DSCP_EF_TOS: u32 = 0xB8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Kind {
    /// PC → Pi: Game L/R + Chat.
    Audio = 1,
    /// Pi → PC: headset microphone.
    Mic = 2,
    Hello = 3,
    Challenge = 4,
    Auth = 5,
    Welcome = 6,
    Reject = 7,
    Ping = 8,
    Pong = 9,
    Stats = 10,
    Bye = 11,
    Beacon = 12,
    /// PC → receiver: restart the service. Older receivers ignore it.
    Restart = 13,
    /// Receiver → PC: answer to `Restart`, sent before restarting.
    RestartAck = 14,
}

impl Kind {
    pub fn from_u8(v: u8) -> Option<Kind> {
        Some(match v {
            1 => Kind::Audio,
            2 => Kind::Mic,
            3 => Kind::Hello,
            4 => Kind::Challenge,
            5 => Kind::Auth,
            6 => Kind::Welcome,
            7 => Kind::Reject,
            8 => Kind::Ping,
            9 => Kind::Pong,
            10 => Kind::Stats,
            11 => Kind::Bye,
            12 => Kind::Beacon,
            13 => Kind::Restart,
            14 => Kind::RestartAck,
            _ => return None,
        })
    }
}

/// Audio payload encoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Codec {
    /// Signed 16-bit little-endian PCM, interleaved.
    Pcm16 = 0,
    /// Opus streams, each prefixed by its `u16` length (see `codec`).
    /// Used while the Wi-Fi link is weak.
    Opus = 1,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum RejectReason {
    BadPassword = 1,
    VersionMismatch = 2,
    /// The Pi has no password configured yet (`audiorelay install` not run).
    NoPassword = 3,
    TooManyClients = 4,
    /// Sent when a packet arrives with an unknown or expired session.
    UnknownSession = 5,
}

impl RejectReason {
    pub fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            1 => Self::BadPassword,
            2 => Self::VersionMismatch,
            3 => Self::NoPassword,
            4 => Self::TooManyClients,
            5 => Self::UnknownSession,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub version: u8,
    pub kind: u8,
    pub session: u32,
}

#[derive(Debug, PartialEq, Eq)]
pub enum DecodeError {
    TooShort,
    BadMagic,
    BadKind,
    BadField,
}

pub type Result<T> = core::result::Result<T, DecodeError>;

// ---------------------------------------------------------------------------
// Little byte cursor helpers (no allocation).

pub struct Writer<'a> {
    buf: &'a mut [u8],
    pos: usize,
}

impl<'a> Writer<'a> {
    pub fn new(buf: &'a mut [u8]) -> Self {
        Writer { buf, pos: 0 }
    }
    pub fn len(&self) -> usize {
        self.pos
    }
    pub fn is_empty(&self) -> bool {
        self.pos == 0
    }
    pub fn u8(&mut self, v: u8) -> &mut Self {
        self.buf[self.pos] = v;
        self.pos += 1;
        self
    }
    pub fn u16(&mut self, v: u16) -> &mut Self {
        self.bytes(&v.to_le_bytes())
    }
    pub fn i16(&mut self, v: i16) -> &mut Self {
        self.bytes(&v.to_le_bytes())
    }
    pub fn u32(&mut self, v: u32) -> &mut Self {
        self.bytes(&v.to_le_bytes())
    }
    pub fn u64(&mut self, v: u64) -> &mut Self {
        self.bytes(&v.to_le_bytes())
    }
    pub fn i64(&mut self, v: i64) -> &mut Self {
        self.bytes(&v.to_le_bytes())
    }
    pub fn bytes(&mut self, b: &[u8]) -> &mut Self {
        self.buf[self.pos..self.pos + b.len()].copy_from_slice(b);
        self.pos += b.len();
        self
    }
    /// Short string: u8 length + UTF-8 bytes (truncated to 255 bytes on a
    /// char boundary).
    pub fn str(&mut self, s: &str) -> &mut Self {
        let mut end = s.len().min(255);
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        self.u8(end as u8).bytes(&s.as_bytes()[..end])
    }
    pub fn header(&mut self, kind: Kind, session: u32) -> &mut Self {
        self.bytes(&MAGIC).u8(PROTOCOL_VERSION).u8(kind as u8).u32(session)
    }
}

pub struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        Reader { buf, pos: 0 }
    }
    pub fn remaining(&self) -> usize {
        self.buf.len() - self.pos
    }
    pub fn rest(&self) -> &'a [u8] {
        &self.buf[self.pos..]
    }
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        if self.remaining() < n {
            return Err(DecodeError::TooShort);
        }
        let s = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }
    pub fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
    pub fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into().unwrap()))
    }
    pub fn i16(&mut self) -> Result<i16> {
        Ok(i16::from_le_bytes(self.take(2)?.try_into().unwrap()))
    }
    pub fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    pub fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
    pub fn i64(&mut self) -> Result<i64> {
        Ok(i64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
    pub fn array<const N: usize>(&mut self) -> Result<[u8; N]> {
        Ok(self.take(N)?.try_into().unwrap())
    }
    pub fn str(&mut self) -> Result<&'a str> {
        let n = self.u8()? as usize;
        core::str::from_utf8(self.take(n)?).map_err(|_| DecodeError::BadField)
    }
}

/// Parses the common header. Accepts any protocol version so that the caller
/// can answer a mismatch with a `Reject`.
pub fn read_header(buf: &[u8]) -> Result<(Header, Reader<'_>)> {
    let mut r = Reader::new(buf);
    if r.array::<2>()? != MAGIC {
        return Err(DecodeError::BadMagic);
    }
    let version = r.u8()?;
    let kind = r.u8()?;
    let session = r.u32()?;
    Ok((Header { version, kind, session }, r))
}

// ---------------------------------------------------------------------------
// Audio (PC → Pi) and Mic (Pi → PC) packets share one layout.

/// Size of the audio header after the common header.
pub const AUDIO_HEADER_LEN: usize = 22;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioHeader {
    /// Packet sequence number, +1 per packet, wraps.
    pub seq: u32,
    /// Sender clock (µs) at which the first frame of the packet was captured.
    pub capture_ts: u64,
    /// Time (µs) between `capture_ts` and the moment the packet was sent.
    /// Send time minus `capture_ts` (µs). Negative when a packet leaves
    /// before its nominal capture time: Windows hands over 10 ms of sound
    /// at once, so the later packets of a block are sent ahead of time.
    pub send_offset_us: i16,
    pub codec: u8,
    pub channels: u8,
    pub frames: u16,
    pub sample_rate: u32,
}

/// Writes header + audio header + interleaved samples. Returns the packet
/// length. `samples.len()` must be `frames * channels`.
pub fn write_audio(
    buf: &mut [u8],
    kind: Kind,
    session: u32,
    h: &AudioHeader,
    samples: &[i16],
) -> usize {
    debug_assert_eq!(samples.len(), h.frames as usize * h.channels as usize);
    let mut w = Writer::new(buf);
    w.header(kind, session)
        .u32(h.seq)
        .u64(h.capture_ts)
        .u16(h.send_offset_us as u16)
        .u8(h.codec)
        .u8(h.channels)
        .u16(h.frames)
        .u32(h.sample_rate);
    let start = w.len();
    let end = start + samples.len() * 2;
    let out = &mut buf[start..end];
    for (i, s) in samples.iter().enumerate() {
        let b = s.to_le_bytes();
        out[2 * i] = b[0];
        out[2 * i + 1] = b[1];
    }
    end
}

/// Writes header + audio header + an already encoded payload.
pub fn write_audio_raw(buf: &mut [u8], kind: Kind, session: u32, h: &AudioHeader, payload: &[u8]) -> usize {
    let mut w = Writer::new(buf);
    w.header(kind, session)
        .u32(h.seq)
        .u64(h.capture_ts)
        .u16(h.send_offset_us as u16)
        .u8(h.codec)
        .u8(h.channels)
        .u16(h.frames)
        .u32(h.sample_rate)
        .bytes(payload);
    w.len()
}

/// Parses the audio header and returns it with the payload: raw
/// little-endian samples, or the compressed streams.
pub fn read_audio<'a>(r: &mut Reader<'a>) -> Result<(AudioHeader, &'a [u8])> {
    let h = AudioHeader {
        seq: r.u32()?,
        capture_ts: r.u64()?,
        send_offset_us: r.u16()? as i16,
        codec: r.u8()?,
        channels: r.u8()?,
        frames: r.u16()?,
        sample_rate: r.u32()?,
    };
    if h.channels == 0 || h.frames == 0 {
        return Err(DecodeError::BadField);
    }
    if h.codec == Codec::Opus as u8 {
        return Ok((h, r.rest()));
    }
    if h.codec != Codec::Pcm16 as u8 {
        return Err(DecodeError::BadField);
    }
    let need = h.frames as usize * h.channels as usize * 2;
    let payload = r.rest();
    if payload.len() < need {
        return Err(DecodeError::TooShort);
    }
    Ok((h, &payload[..need]))
}

// ---------------------------------------------------------------------------
// Handshake.
//
//   PC  → Pi  Hello     { client_id, nonce_c, name }
//   Pi  → PC  Challenge { nonce_s, server_name }
//   PC  → Pi  Auth      { client_id, mac_c = HMAC(key, "c" | nonce_c | nonce_s | id) }
//   Pi  → PC  Welcome   { session, mac_s = HMAC(key, "s" | nonce_s | nonce_c | session), ... }
//
// The key is derived from the password set on the Pi, so the password never
// travels on the network, and each side proves it knows it.

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hello<'a> {
    pub client_id: u64,
    pub nonce: [u8; NONCE_LEN],
    pub name: &'a str,
}

pub fn write_hello(buf: &mut [u8], m: &Hello) -> usize {
    let mut w = Writer::new(buf);
    w.header(Kind::Hello, 0).u64(m.client_id).bytes(&m.nonce).str(m.name);
    w.len()
}

pub fn read_hello<'a>(r: &mut Reader<'a>) -> Result<Hello<'a>> {
    Ok(Hello { client_id: r.u64()?, nonce: r.array()?, name: r.str()? })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Challenge<'a> {
    pub nonce: [u8; NONCE_LEN],
    pub server_name: &'a str,
}

pub fn write_challenge(buf: &mut [u8], m: &Challenge) -> usize {
    let mut w = Writer::new(buf);
    w.header(Kind::Challenge, 0).bytes(&m.nonce).str(m.server_name);
    w.len()
}

pub fn read_challenge<'a>(r: &mut Reader<'a>) -> Result<Challenge<'a>> {
    Ok(Challenge { nonce: r.array()?, server_name: r.str()? })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Auth {
    pub client_id: u64,
    pub mac: [u8; MAC_LEN],
}

pub fn write_auth(buf: &mut [u8], m: &Auth) -> usize {
    let mut w = Writer::new(buf);
    w.header(Kind::Auth, 0).u64(m.client_id).bytes(&m.mac);
    w.len()
}

pub fn read_auth(r: &mut Reader) -> Result<Auth> {
    Ok(Auth { client_id: r.u64()?, mac: r.array()? })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Welcome {
    pub mac: [u8; MAC_LEN],
    /// Frames per packet the client must use for the upstream stream.
    pub frames_per_packet: u16,
    /// Microphone stream format (0 channels = no microphone right now; the
    /// Pi then sends silence at 48 kHz).
    pub mic_rate: u32,
    pub server_build: u32,
}

pub fn write_welcome(buf: &mut [u8], session: u32, m: &Welcome) -> usize {
    let mut w = Writer::new(buf);
    w.header(Kind::Welcome, session)
        .bytes(&m.mac)
        .u16(m.frames_per_packet)
        .u32(m.mic_rate)
        .u32(m.server_build);
    w.len()
}

pub fn read_welcome(r: &mut Reader) -> Result<Welcome> {
    Ok(Welcome {
        mac: r.array()?,
        frames_per_packet: r.u16()?,
        mic_rate: r.u32()?,
        server_build: r.u32()?,
    })
}

/// Frozen layout: header (sender's version), reason u8, server protocol u8.
pub fn write_reject(buf: &mut [u8], reason: RejectReason) -> usize {
    let mut w = Writer::new(buf);
    w.header(Kind::Reject, 0).u8(reason as u8).u8(PROTOCOL_VERSION);
    w.len()
}

/// Returns (reason byte, peer protocol version).
pub fn read_reject(r: &mut Reader) -> Result<(u8, u8)> {
    Ok((r.u8()?, r.u8()?))
}

// ---------------------------------------------------------------------------
// Clock sync and keepalive.

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Ping {
    /// PC clock (µs) when the ping was sent.
    pub t1: u64,
    /// Current estimate of `pi_clock - pc_clock` (µs); meaningless unless
    /// `flags & PING_OFFSET_VALID`.
    pub offset_us: i64,
    /// Round-trip time of the sample used for `offset_us` (µs).
    pub rtt_us: u32,
    /// Windows-side latency before capture (engine period), µs.
    pub capture_us: u32,
    pub flags: u8,
}

pub const PING_OFFSET_VALID: u8 = 1;
pub const PING_PAUSED: u8 = 2;

pub fn write_ping(buf: &mut [u8], session: u32, m: &Ping) -> usize {
    let mut w = Writer::new(buf);
    w.header(Kind::Ping, session)
        .u64(m.t1)
        .i64(m.offset_us)
        .u32(m.rtt_us)
        .u32(m.capture_us)
        .u8(m.flags);
    w.len()
}

pub fn read_ping(r: &mut Reader) -> Result<Ping> {
    Ok(Ping {
        t1: r.u64()?,
        offset_us: r.i64()?,
        rtt_us: r.u32()?,
        capture_us: r.u32()?,
        flags: r.u8()?,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pong {
    pub t1: u64,
    /// Pi clock when the ping was received.
    pub t2: u64,
    /// Pi clock when the pong was sent.
    pub t3: u64,
}

pub fn write_pong(buf: &mut [u8], session: u32, m: &Pong) -> usize {
    let mut w = Writer::new(buf);
    w.header(Kind::Pong, session).u64(m.t1).u64(m.t2).u64(m.t3);
    w.len()
}

pub fn read_pong(r: &mut Reader) -> Result<Pong> {
    Ok(Pong { t1: r.u64()?, t2: r.u64()?, t3: r.u64()? })
}

/// `mac` is `auth::restart_mac`: the session id alone travels in clear in
/// every packet, so it is not enough to allow a restart.
pub fn write_restart(buf: &mut [u8], session: u32, mac: &[u8; MAC_LEN]) -> usize {
    let mut w = Writer::new(buf);
    w.header(Kind::Restart, session).bytes(mac);
    w.len()
}

pub fn read_restart(r: &mut Reader) -> Result<[u8; MAC_LEN]> {
    r.array()
}

/// `accepted` is false when the receiver cannot restart by itself (Android).
pub fn write_restart_ack(buf: &mut [u8], session: u32, accepted: bool) -> usize {
    let mut w = Writer::new(buf);
    w.header(Kind::RestartAck, session).u8(accepted as u8);
    w.len()
}

pub fn read_restart_ack(r: &mut Reader) -> Result<bool> {
    Ok(r.u8()? != 0)
}

pub fn write_bye(buf: &mut [u8], session: u32) -> usize {
    let mut w = Writer::new(buf);
    w.header(Kind::Bye, session);
    w.len()
}

// ---------------------------------------------------------------------------
// Beacon (frozen layout): header, server protocol u8, port u16, name.
// Since the headset flag: one more byte (0 = no headset, 1 = headset), which
// older PCs ignore and older receivers do not send.

pub fn write_beacon(buf: &mut [u8], port: u16, name: &str, headset: bool) -> usize {
    let mut w = Writer::new(buf);
    w.header(Kind::Beacon, 0).u8(PROTOCOL_VERSION).u16(port).str(name).u8(headset as u8);
    w.len()
}

/// Returns (protocol, port, name, headset plugged in; None = not told).
pub fn read_beacon<'a>(r: &mut Reader<'a>) -> Result<(u8, u16, &'a str, Option<bool>)> {
    Ok((r.u8()?, r.u16()?, r.str()?, r.u8().ok().map(|v| v != 0)))
}

// ---------------------------------------------------------------------------
// Statistics (Pi → PC, about 2 per second, per client).

/// Link type of the Pi's default route.
pub const LINK_UNKNOWN: u8 = 0;
pub const LINK_ETHERNET: u8 = 1;
pub const LINK_WIFI: u8 = 2;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Stats {
    /// Number of latency samples in this window (0 = no audio / no sync).
    pub samples: u32,
    /// PC capture → ready to play on the Pi, measured part (µs).
    pub latency_avg_us: u32,
    pub latency_min_us: u32,
    pub latency_max_us: u32,
    pub latency_p99_us: u32,
    /// Breakdown (averages, µs). Sum ≈ latency_avg_us.
    pub packetize_us: u32,
    pub network_us: u32,
    pub jitter_buffer_us: u32,
    pub alsa_buffer_us: u32,
    /// Network jitter: p99 − min of one-way delay (µs).
    pub jitter_us: u32,
    /// Current jitter buffer safety margin (µs).
    pub target_margin_us: u32,
    /// Cumulative counters for this client.
    pub packets_received: u32,
    pub packets_lost: u32,
    pub packets_late: u32,
    /// Cumulative ALSA underruns (playback) since the service started.
    pub alsa_underruns: u32,
    pub mic_overruns: u32,
    /// Pi CPU load, per mille.
    pub cpu_permille: u16,
    pub link: u8,
    /// Wi-Fi signal (dBm, 0 = unknown) and quality (0–100, 255 = unknown).
    pub wifi_dbm: i16,
    pub wifi_quality: u8,
    pub clients: u8,
    /// Echo of the Windows capture latency the client reported (µs).
    pub capture_us: u32,
    pub server_build: u32,
    pub headset: String,
    pub route: String,
}

pub fn write_stats(buf: &mut [u8], session: u32, s: &Stats) -> usize {
    let mut w = Writer::new(buf);
    w.header(Kind::Stats, session)
        .u32(s.samples)
        .u32(s.latency_avg_us)
        .u32(s.latency_min_us)
        .u32(s.latency_max_us)
        .u32(s.latency_p99_us)
        .u32(s.packetize_us)
        .u32(s.network_us)
        .u32(s.jitter_buffer_us)
        .u32(s.alsa_buffer_us)
        .u32(s.jitter_us)
        .u32(s.target_margin_us)
        .u32(s.packets_received)
        .u32(s.packets_lost)
        .u32(s.packets_late)
        .u32(s.alsa_underruns)
        .u32(s.mic_overruns)
        .u16(s.cpu_permille)
        .u8(s.link)
        .i16(s.wifi_dbm)
        .u8(s.wifi_quality)
        .u8(s.clients)
        .u32(s.capture_us)
        .u32(s.server_build)
        .str(&s.headset)
        .str(&s.route);
    w.len()
}

pub fn read_stats(r: &mut Reader) -> Result<Stats> {
    Ok(Stats {
        samples: r.u32()?,
        latency_avg_us: r.u32()?,
        latency_min_us: r.u32()?,
        latency_max_us: r.u32()?,
        latency_p99_us: r.u32()?,
        packetize_us: r.u32()?,
        network_us: r.u32()?,
        jitter_buffer_us: r.u32()?,
        alsa_buffer_us: r.u32()?,
        jitter_us: r.u32()?,
        target_margin_us: r.u32()?,
        packets_received: r.u32()?,
        packets_lost: r.u32()?,
        packets_late: r.u32()?,
        alsa_underruns: r.u32()?,
        mic_overruns: r.u32()?,
        cpu_permille: r.u16()?,
        link: r.u8()?,
        wifi_dbm: r.i16()?,
        wifi_quality: r.u8()?,
        clients: r.u8()?,
        capture_us: r.u32()?,
        server_build: r.u32()?,
        headset: r.str()?.to_string(),
        route: r.str()?.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_roundtrip() {
        let mut buf = [0u8; MAX_PACKET];
        let samples: Vec<i16> = (0..360).map(|i| (i * 91 - 16000) as i16).collect();
        let h = AudioHeader {
            seq: 0xFFFF_FFFE,
            capture_ts: 123_456_789,
            send_offset_us: 2500,
            codec: Codec::Pcm16 as u8,
            channels: 3,
            frames: 120,
            sample_rate: SAMPLE_RATE,
        };
        let n = write_audio(&mut buf, Kind::Audio, 42, &h, &samples);
        assert_eq!(n, HEADER_LEN + AUDIO_HEADER_LEN + 720);
        let (hd, mut r) = read_header(&buf[..n]).unwrap();
        assert_eq!(hd, Header { version: PROTOCOL_VERSION, kind: Kind::Audio as u8, session: 42 });
        let (h2, payload) = read_audio(&mut r).unwrap();
        assert_eq!(h2, h);
        let back: Vec<i16> =
            payload.chunks_exact(2).map(|c| i16::from_le_bytes([c[0], c[1]])).collect();
        assert_eq!(back, samples);
    }

    #[test]
    fn truncated_audio_is_rejected() {
        let mut buf = [0u8; MAX_PACKET];
        let h = AudioHeader {
            seq: 1,
            capture_ts: 1,
            send_offset_us: 0,
            codec: 0,
            channels: 1,
            frames: 10,
            sample_rate: 48000,
        };
        let n = write_audio(&mut buf, Kind::Mic, 1, &h, &[0; 10]);
        let (_, mut r) = read_header(&buf[..n - 1]).unwrap();
        assert_eq!(read_audio(&mut r), Err(DecodeError::TooShort));
    }

    #[test]
    fn handshake_roundtrip() {
        let mut buf = [0u8; MAX_PACKET];
        let hello = Hello { client_id: 7, nonce: [3; NONCE_LEN], name: "PC-fixe" };
        let n = write_hello(&mut buf, &hello);
        let (_, mut r) = read_header(&buf[..n]).unwrap();
        assert_eq!(read_hello(&mut r).unwrap(), hello);

        let w = Welcome { mac: [9; MAC_LEN], frames_per_packet: 120, mic_rate: 48000, server_build: 12 };
        let n = write_welcome(&mut buf, 99, &w);
        let (h, mut r) = read_header(&buf[..n]).unwrap();
        assert_eq!(h.session, 99);
        assert_eq!(read_welcome(&mut r).unwrap(), w);
    }

    #[test]
    fn stats_roundtrip() {
        let mut buf = [0u8; MAX_PACKET];
        let s = Stats {
            samples: 400,
            latency_avg_us: 9000,
            wifi_dbm: -55,
            headset: "SteelSeries Arctis 7".into(),
            route: "Game + Chat + Micro".into(),
            ..Default::default()
        };
        let n = write_stats(&mut buf, 5, &s);
        let (_, mut r) = read_header(&buf[..n]).unwrap();
        assert_eq!(read_stats(&mut r).unwrap(), s);
    }

    #[test]
    fn restart_roundtrip() {
        let mut buf = [0u8; MAX_PACKET];
        let n = write_restart(&mut buf, 7, &[9; MAC_LEN]);
        let (h, mut r) = read_header(&buf[..n]).unwrap();
        assert_eq!((Kind::from_u8(h.kind), h.session), (Some(Kind::Restart), 7));
        assert_eq!(read_restart(&mut r), Ok([9; MAC_LEN]));
        let n = write_restart_ack(&mut buf, 7, true);
        let (h, mut r) = read_header(&buf[..n]).unwrap();
        assert_eq!(Kind::from_u8(h.kind), Some(Kind::RestartAck));
        assert_eq!(read_restart_ack(&mut r), Ok(true));
    }

    #[test]
    fn beacon_and_reject_layouts() {
        let mut buf = [0u8; 64];
        for on in [false, true] {
            let n = write_beacon(&mut buf, DEFAULT_PORT, "audiorelay", on);
            let (h, mut r) = read_header(&buf[..n]).unwrap();
            assert_eq!(h.kind, Kind::Beacon as u8);
            assert_eq!(read_beacon(&mut r).unwrap(), (PROTOCOL_VERSION, DEFAULT_PORT, "audiorelay", Some(on)));
            // Receiver from before the headset flag.
            let (_, mut r) = read_header(&buf[..n - 1]).unwrap();
            assert_eq!(read_beacon(&mut r).unwrap(), (PROTOCOL_VERSION, DEFAULT_PORT, "audiorelay", None));
        }
        let n = write_reject(&mut buf, RejectReason::VersionMismatch);
        let (_, mut r) = read_header(&buf[..n]).unwrap();
        assert_eq!(read_reject(&mut r).unwrap(), (2, PROTOCOL_VERSION));
    }

    #[test]
    fn long_strings_are_truncated_on_char_boundary() {
        let mut buf = [0u8; 600];
        let s = "é".repeat(200); // 400 bytes
        let mut w = Writer::new(&mut buf);
        w.str(&s);
        let n = w.len();
        let mut r = Reader::new(&buf[..n]);
        let back = r.str().unwrap();
        assert_eq!(back.len(), 254);
    }
}
