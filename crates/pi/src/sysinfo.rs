//! CPU load, network link and Wi-Fi signal, read from /proc and /sys.

use audiorelay_core::proto::{LINK_ETHERNET, LINK_UNKNOWN, LINK_WIFI};

#[derive(Default)]
pub struct CpuMeter {
    last_total: u64,
    last_idle: u64,
}

impl CpuMeter {
    /// CPU load since the previous call, per mille.
    pub fn sample(&mut self) -> u16 {
        let Ok(text) = std::fs::read_to_string("/proc/stat") else { return 0 };
        let (total, idle) = parse_proc_stat(&text);
        let dt = total.saturating_sub(self.last_total);
        let di = idle.saturating_sub(self.last_idle);
        self.last_total = total;
        self.last_idle = idle;
        if dt == 0 {
            return 0;
        }
        ((dt - di.min(dt)) * 1000 / dt) as u16
    }
}

/// Returns (total, idle+iowait) jiffies from the aggregate "cpu" line.
pub fn parse_proc_stat(text: &str) -> (u64, u64) {
    let Some(line) = text.lines().find(|l| l.starts_with("cpu ")) else { return (0, 0) };
    let v: Vec<u64> = line.split_whitespace().skip(1).filter_map(|x| x.parse().ok()).collect();
    let total: u64 = v.iter().take(8).sum();
    let idle = v.get(3).copied().unwrap_or(0) + v.get(4).copied().unwrap_or(0);
    (total, idle)
}

/// Interface carrying the default route.
pub fn default_iface() -> Option<String> {
    let text = std::fs::read_to_string("/proc/net/route").ok()?;
    parse_default_route(&text)
}

pub fn parse_default_route(text: &str) -> Option<String> {
    text.lines().skip(1).find_map(|l| {
        let f: Vec<&str> = l.split_whitespace().collect();
        (f.len() > 2 && f[1] == "00000000").then(|| f[0].to_string())
    })
}

pub fn is_wireless(iface: &str) -> bool {
    std::path::Path::new(&format!("/sys/class/net/{iface}/wireless")).exists()
        || std::path::Path::new(&format!("/sys/class/net/{iface}/phy80211")).exists()
}

/// The Wi-Fi interface the sound travels on: the one with the default
/// route (a USB 5 GHz adapter can sit next to the built-in Wi-Fi), else the
/// first one.
pub fn wifi_iface() -> Option<String> {
    default_iface().filter(|i| is_wireless(i)).or_else(|| wireless_ifaces().into_iter().next())
}

/// Address of the access point a wireless interface is connected to.
pub fn access_point(iface: &str) -> Option<[u8; 6]> {
    const SIOCGIWAP: u32 = 0x8B15;
    // struct iwreq: interface name, then a sockaddr with the address.
    #[repr(C, align(8))]
    struct IwReq([u8; 32]);
    let mut r = IwReq([0; 32]);
    let n = iface.as_bytes();
    if n.len() > 15 {
        return None;
    }
    r.0[..n.len()].copy_from_slice(n);
    let ok = unsafe {
        let fd = libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0);
        if fd < 0 {
            return None;
        }
        let ok = libc::ioctl(fd, SIOCGIWAP as _, &mut r) == 0;
        libc::close(fd);
        ok
    };
    let ap: [u8; 6] = r.0[18..24].try_into().ok()?;
    (ok && ap != [0; 6]).then_some(ap)
}

/// Helper interface created by `audiorelay roam`; it only receives beacons.
pub const AWAKE_IFACE: &str = "ar-awake";

/// All wireless interfaces, without our own helper one.
pub fn wireless_ifaces() -> Vec<String> {
    let mut v = Vec::new();
    if let Ok(rd) = std::fs::read_dir("/sys/class/net") {
        for e in rd.flatten() {
            let n = e.file_name().to_string_lossy().to_string();
            if n != AWAKE_IFACE && is_wireless(&n) {
                v.push(n);
            }
        }
    }
    v.sort();
    v
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LinkInfo {
    pub link: u8,
    pub dbm: i16,
    pub quality: u8,
}

pub fn link_info() -> LinkInfo {
    let Some(iface) = default_iface() else { return LinkInfo { link: LINK_UNKNOWN, dbm: 0, quality: 255 } };
    if !is_wireless(&iface) {
        return LinkInfo { link: LINK_ETHERNET, dbm: 0, quality: 255 };
    }
    let text = std::fs::read_to_string("/proc/net/wireless").unwrap_or_default();
    let (q, dbm) = parse_wireless(&text, &iface).unwrap_or((255, 0));
    LinkInfo { link: LINK_WIFI, dbm, quality: q }
}

/// Returns (quality 0–100, signal dBm) for an interface from /proc/net/wireless.
pub fn parse_wireless(text: &str, iface: &str) -> Option<(u8, i16)> {
    for l in text.lines().skip(2) {
        let Some((name, rest)) = l.split_once(':') else { continue };
        if name.trim() != iface {
            continue;
        }
        let f: Vec<&str> = rest.split_whitespace().collect();
        let link: f32 = f.get(1)?.trim_end_matches('.').parse().ok()?;
        let level: f32 = f.get(2)?.trim_end_matches('.').parse().ok()?;
        // Link quality is usually out of 70.
        let q = ((link / 70.0) * 100.0).clamp(0.0, 100.0) as u8;
        let dbm = if level > 0.0 { level - 256.0 } else { level };
        return Some((q, dbm as i16));
    }
    None
}

pub fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|s| s.trim().to_string())
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "audiorelay".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proc_stat() {
        let (t, i) = parse_proc_stat("cpu  100 0 50 800 50 0 0 0 0 0\ncpu0 1 2 3\n");
        assert_eq!((t, i), (1000, 850));
    }

    #[test]
    fn route() {
        let t = "Iface\tDestination\tGateway \tFlags\nwlan0\t0001A8C0\t00000000\t0001\nwlan0\t00000000\t0101A8C0\t0003\n";
        assert_eq!(parse_default_route(t).as_deref(), Some("wlan0"));
    }

    #[test]
    fn wireless() {
        let t = "Inter-| sta-|   Quality        |   Discarded packets\n face | tus | link level noise |  nwid  crypt\n wlan0: 0000   56.  -54.  -256        0      0\n";
        assert_eq!(parse_wireless(t, "wlan0"), Some((80, -54)));
        assert_eq!(parse_wireless(t, "wlan1"), None);
    }
}

/// Counters of the Wi-Fi link, from `iw dev <iface> station dump`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WifiStation {
    pub ap: String,
    pub signal: String,
    pub tx_bitrate: String,
    pub rx_bitrate: String,
    pub tx_retries: u64,
    pub tx_failed: u64,
    pub beacon_loss: u64,
}

pub fn parse_station(text: &str) -> Option<WifiStation> {
    let mut w = WifiStation::default();
    for line in text.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("Station ") {
            w.ap = rest.split_whitespace().next().unwrap_or("").to_string();
            continue;
        }
        let Some((k, v)) = t.split_once(':') else { continue };
        let v = v.trim();
        let num = || v.split_whitespace().next().and_then(|n| n.parse::<u64>().ok()).unwrap_or(0);
        match k.trim() {
            "signal" => w.signal = v.split_whitespace().take(2).collect::<Vec<_>>().join(" "),
            "tx bitrate" => w.tx_bitrate = v.split_whitespace().take(2).collect::<Vec<_>>().join(" "),
            "rx bitrate" => w.rx_bitrate = v.split_whitespace().take(2).collect::<Vec<_>>().join(" "),
            "tx retries" => w.tx_retries = num(),
            "tx failed" => w.tx_failed = num(),
            "beacon loss" => w.beacon_loss = num(),
            _ => {}
        }
    }
    (!w.ap.is_empty()).then_some(w)
}

/// The first wireless interface's link counters (runs `iw`; not for the
/// audio thread).
pub fn wifi_station() -> Option<WifiStation> {
    let iface = wifi_iface()?;
    let out = std::process::Command::new("iw").args(["dev", &iface, "station", "dump"]).output().ok()?;
    parse_station(&String::from_utf8_lossy(&out.stdout))
}

#[cfg(test)]
mod station_tests {
    use super::*;

    #[test]
    fn parses_station_dump() {
        let t = "Station aa:bb:cc:dd:ee:ff (on wlan0)\n\tinactive time:\t10 ms\n\ttx retries:\t1234\n\ttx failed:\t5\n\tbeacon loss:\t2\n\tsignal:  \t-33 [-33] dBm\n\ttx bitrate:\t65.0 MBit/s\n\trx bitrate:\t72.2 MBit/s\n";
        let w = parse_station(t).unwrap();
        assert_eq!(w.ap, "aa:bb:cc:dd:ee:ff");
        assert_eq!((w.tx_retries, w.tx_failed, w.beacon_loss), (1234, 5, 2));
        assert_eq!(w.tx_bitrate, "65.0 MBit/s");
        assert_eq!(w.signal, "-33 [-33]");
    }
}
