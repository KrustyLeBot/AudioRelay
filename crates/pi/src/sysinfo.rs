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
        let Ok(text) = std::fs::read_to_string("/proc/stat") else {
            return 0;
        };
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
    let Some(line) = text.lines().find(|l| l.starts_with("cpu ")) else {
        return (0, 0);
    };
    let v: Vec<u64> = line
        .split_whitespace()
        .skip(1)
        .filter_map(|x| x.parse().ok())
        .collect();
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

/// All wireless interfaces.
pub fn wireless_ifaces() -> Vec<String> {
    let mut v = Vec::new();
    if let Ok(rd) = std::fs::read_dir("/sys/class/net") {
        for e in rd.flatten() {
            let n = e.file_name().to_string_lossy().to_string();
            if is_wireless(&n) {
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
    let Some(iface) = default_iface() else {
        return LinkInfo {
            link: LINK_UNKNOWN,
            dbm: 0,
            quality: 255,
        };
    };
    if !is_wireless(&iface) {
        return LinkInfo {
            link: LINK_ETHERNET,
            dbm: 0,
            quality: 255,
        };
    }
    let text = std::fs::read_to_string("/proc/net/wireless").unwrap_or_default();
    let (q, dbm) = parse_wireless(&text, &iface).unwrap_or((255, 0));
    LinkInfo {
        link: LINK_WIFI,
        dbm,
        quality: q,
    }
}

/// Returns (quality 0–100, signal dBm) for an interface from /proc/net/wireless.
pub fn parse_wireless(text: &str, iface: &str) -> Option<(u8, i16)> {
    for l in text.lines().skip(2) {
        let Some((name, rest)) = l.split_once(':') else {
            continue;
        };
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
