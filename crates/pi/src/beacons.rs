//! Signal of every access point around, from the beacons that reach the
//! helper monitor interface (see `install::keep_awake`). Each access point
//! sends about ten per second, so this follows the signals continuously
//! and without any scan.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq)]
pub struct Beacon {
    pub bssid: [u8; 6],
    pub ssid: Vec<u8>,
    pub freq: u16,
    pub dbm: i8,
}

/// Parses a radiotap frame holding a beacon.
pub fn parse(f: &[u8]) -> Option<Beacon> {
    let u16le = |at: usize| Some(u16::from_le_bytes(f.get(at..at + 2)?.try_into().ok()?));
    let u32le = |at: usize| Some(u32::from_le_bytes(f.get(at..at + 4)?.try_into().ok()?));
    let rt_len = u16le(2)? as usize;
    let present = u32le(4)?;
    // Bit 31: one more "present" word follows.
    let mut at = 8;
    let mut word = present;
    while word & (1 << 31) != 0 {
        word = u32le(at)?;
        at += 4;
    }
    let has = |bit: u32| present & (1 << bit) != 0;
    if has(0) {
        at = at.next_multiple_of(8) + 8; // TSFT
    }
    at += has(1) as usize + has(2) as usize; // flags, rate
    let mut freq = 0;
    if has(3) {
        at = at.next_multiple_of(2);
        freq = u16le(at)?;
        at += 4;
    }
    if has(4) {
        at = at.next_multiple_of(2) + 2; // FHSS
    }
    if !has(5) || at >= rt_len {
        return None;
    }
    let dbm = *f.get(at)? as i8;
    let m = f.get(rt_len..)?;
    // 24 bytes of header, 12 fixed ones, then the SSID element.
    if m.len() < 38 || m[0] != 0x80 || m[36] != 0 {
        return None;
    }
    let ssid = m.get(38..38 + m[37] as usize)?.to_vec();
    Some(Beacon { bssid: m[16..22].try_into().ok()?, ssid, freq, dbm })
}

/// Raw socket on the monitor interface; the kernel only hands over beacons.
pub struct Listener(OwnedFd);

impl Listener {
    pub fn open(iface: &str) -> io::Result<Listener> {
        let name = std::ffi::CString::new(iface)?;
        unsafe {
            // Protocol 0: nothing is received before the filter is in place.
            let fd = libc::socket(libc::AF_PACKET, libc::SOCK_RAW | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK, 0);
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            let fd = OwnedFd::from_raw_fd(fd);
            let op = |code: u16, jt: u8, jf: u8, k: u32| libc::sock_filter { code, jt, jf, k };
            let mut prog = [
                op(0x30, 0, 0, 2),    // A = radiotap length (low byte)
                op(0x07, 0, 0, 0),    // X = A
                op(0x50, 0, 0, 0),    // A = first byte of the frame
                op(0x15, 0, 1, 0x80), // beacon?
                op(0x06, 0, 0, 256),  // keep its start
                op(0x06, 0, 0, 0),    // drop
            ];
            let f = libc::sock_fprog { len: prog.len() as u16, filter: prog.as_mut_ptr() };
            let len = std::mem::size_of::<libc::sock_fprog>() as libc::socklen_t;
            if libc::setsockopt(fd.as_raw_fd(), libc::SOL_SOCKET, libc::SO_ATTACH_FILTER, &f as *const _ as *const libc::c_void, len) != 0 {
                return Err(io::Error::last_os_error());
            }
            let mut a: libc::sockaddr_ll = std::mem::zeroed();
            a.sll_family = libc::AF_PACKET as u16;
            a.sll_protocol = (libc::ETH_P_ALL as u16).to_be();
            a.sll_ifindex = libc::if_nametoindex(name.as_ptr()) as i32;
            if a.sll_ifindex == 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::bind(fd.as_raw_fd(), &a as *const _ as *const libc::sockaddr, std::mem::size_of_val(&a) as libc::socklen_t) != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Listener(fd))
        }
    }

    /// Gives every beacon waiting to `f`. An error means that the
    /// interface is gone.
    pub fn drain(&self, mut f: impl FnMut(Beacon)) -> io::Result<()> {
        let mut buf = [0u8; 256];
        loop {
            let n = unsafe { libc::recv(self.0.as_raw_fd(), buf.as_mut_ptr() as *mut libc::c_void, buf.len(), 0) };
            if n < 0 {
                let e = io::Error::last_os_error();
                return match e.kind() {
                    io::ErrorKind::WouldBlock => Ok(()),
                    io::ErrorKind::Interrupted => continue,
                    _ => Err(e),
                };
            }
            if let Some(b) = parse(&buf[..n as usize]) {
                f(b);
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct Ap {
    pub bssid: [u8; 6],
    pub ssid: Vec<u8>,
    pub freq: u16,
    /// Smoothed over about 300 ms.
    pub dbm: f32,
    heard: u32,
    last: Instant,
}

impl Ap {
    pub fn id(&self) -> String {
        self.bssid.iter().map(|b| format!("{b:02x}")).collect::<Vec<_>>().join(":")
    }
}

/// Current signals of all access points.
#[derive(Default)]
pub struct Signals(Vec<Ap>);

/// Beacons missing for this long: the current access point is out of reach.
const LOST: Duration = Duration::from_millis(1500);
const LOST_DBM: f32 = -90.0;

/// How much better (dB) another access point must be, or None while the
/// current signal is good enough. The weaker the signal, the sooner.
fn gain_needed(dbm: f32) -> Option<f32> {
    match dbm {
        d if d < -67.0 => Some(5.0),
        d if d < -58.0 => Some(8.0),
        _ => None,
    }
}

impl Signals {
    pub fn add(&mut self, b: Beacon, now: Instant) {
        match self.0.iter_mut().find(|a| a.bssid == b.bssid) {
            Some(a) => {
                if now.duration_since(a.last) > LOST {
                    a.heard = 0;
                    a.dbm = b.dbm as f32;
                }
                a.dbm += (b.dbm as f32 - a.dbm) * 0.35;
                a.heard += 1;
                a.last = now;
                a.freq = b.freq;
                a.ssid = b.ssid;
            }
            None => {
                self.0.retain(|a| now.duration_since(a.last) < Duration::from_secs(30));
                if self.0.len() < 64 {
                    self.0.push(Ap { bssid: b.bssid, ssid: b.ssid, freq: b.freq, dbm: b.dbm as f32, heard: 1, last: now });
                }
            }
        }
    }

    /// The current access point and the one to move to, if a move is worth
    /// its short cut.
    pub fn better(&self, current: [u8; 6], now: Instant) -> Option<(Ap, Ap)> {
        let mut cur = self.0.iter().find(|a| a.bssid == current)?.clone();
        if now.duration_since(cur.last) > LOST {
            cur.dbm = LOST_DBM;
        }
        let gain = gain_needed(cur.dbm)?;
        let best = self
            .0
            .iter()
            .filter(|a| a.bssid != current && a.ssid == cur.ssid && a.heard >= 3 && now.duration_since(a.last) < Duration::from_millis(500))
            .max_by(|a, b| a.dbm.total_cmp(&b.dbm))?;
        (best.dbm >= cur.dbm + gain).then(|| (cur, best.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(bssid: u8, dbm: i8) -> Vec<u8> {
        // As mac80211 writes it: TSFT, flags, rate, channel, signal, then
        // one more present word for the antenna.
        let mut f = vec![0, 0, 0, 0];
        f.extend((0x8000_002fu32).to_le_bytes());
        f.extend((0x20u32).to_le_bytes());
        f.extend([0; 4]); // padding before the 8-byte TSFT
        f.extend([9; 8]);
        f.extend([0, 12]);
        f.extend(5180u16.to_le_bytes());
        f.extend([0, 1]);
        f.push(dbm as u8);
        f.push(0);
        let len = f.len() as u16;
        f[2..4].copy_from_slice(&len.to_le_bytes());
        let mut m = vec![0u8; 36];
        m[0] = 0x80;
        m[16..22].copy_from_slice(&[2, 0, 0, 0, 0, bssid]);
        m.extend([0, 4]);
        m.extend(b"Home");
        f.extend(m);
        f
    }

    #[test]
    fn parses_a_beacon() {
        let b = parse(&frame(7, -61)).unwrap();
        assert_eq!(b, Beacon { bssid: [2, 0, 0, 0, 0, 7], ssid: b"Home".to_vec(), freq: 5180, dbm: -61 });
        // Cut anywhere: refused, no panic.
        let f = frame(7, -61);
        for n in 0..f.len() {
            assert!(parse(&f[..n]).is_none());
        }
    }

    fn feed(s: &mut Signals, t: Instant, ap: u8, dbm: i8) {
        s.add(parse(&frame(ap, dbm)).unwrap(), t);
    }

    #[test]
    fn moves_soon_after_the_signals_cross() {
        let cur = [2, 0, 0, 0, 0, 1];
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut s = Signals::default();
        for i in 0..20 {
            feed(&mut s, at(i * 100), 1, -50);
            feed(&mut s, at(i * 100), 2, -40);
        }
        // Good enough: no move, even with a better one around.
        assert!(s.better(cur, at(2000)).is_none());
        // Through a wall: the current one falls to -74 in one second.
        let mut moved = None;
        for i in 0..10u64 {
            let t = 2000 + i * 100;
            feed(&mut s, at(t), 1, -50 - (i as i8 * 24 / 9));
            feed(&mut s, at(t), 2, -45);
            if s.better(cur, at(t)).is_some() {
                moved = Some(i);
                break;
            }
        }
        let i = moved.expect("must move");
        assert!((4..=7).contains(&i), "after {i} beacons");
    }

    #[test]
    fn a_silent_access_point_is_left() {
        let cur = [2, 0, 0, 0, 0, 1];
        let t0 = Instant::now();
        let mut s = Signals::default();
        feed(&mut s, t0, 1, -50);
        for i in 0..20 {
            feed(&mut s, t0 + Duration::from_millis(i * 100), 2, -70);
        }
        assert_eq!(s.better(cur, t0 + Duration::from_millis(1900)).unwrap().1.bssid[5], 2);
        assert!(s.better(cur, t0 + Duration::from_millis(1400)).is_none());
    }
}
