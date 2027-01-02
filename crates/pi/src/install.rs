//! `audiorelay install | uninstall | update | tune | password`.

use crate::beacons::{Listener, Signals};
use crate::nas;
use crate::server::log;
use audiorelay_core::auth;
use audiorelay_core::config::Config;
use std::io::{self, BufRead, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

pub const BIN_PATH: &str = "/usr/local/bin/audiorelay";
/// On a NAS everything but the unit is under /usr/local: DSM owns /etc and
/// may rebuild it.
pub fn conf_dir() -> &'static Path {
    Path::new(if nas::is_nas() { "/usr/local/etc/audiorelay" } else { "/etc/audiorelay" })
}
fn conf_path() -> PathBuf {
    conf_dir().join("audiorelay.conf")
}
pub fn profiles_path() -> PathBuf {
    conf_dir().join("profiles.conf")
}
pub const UNIT_PATH: &str = "/etc/systemd/system/audiorelay.service";
pub const NM_CONF_PATH: &str = "/etc/NetworkManager/conf.d/99-audiorelay-wifi-powersave.conf";
pub const SERVICE_USER: &str = "audiorelay";
pub const REPO: &str = "KrustyLeBot/AudioRelay";

/// Release asset matching this binary's architecture.
pub const ASSET: &str = if cfg!(target_arch = "aarch64") {
    "audiorelay-aarch64"
} else if cfg!(all(target_arch = "arm", target_feature = "v7")) {
    "audiorelay-armv7"
} else if cfg!(target_arch = "arm") {
    "audiorelay-armv6"
} else if cfg!(target_arch = "x86_64") {
    "audiorelay-x86_64"
} else {
    "audiorelay-unknown"
};

pub const CONF_HEADER: &str = "AudioRelay configuration. Restart after editing: sudo systemctl restart audiorelay
key            : derived from the password (set it with: sudo audiorelay password)
packet_us      : audio packet duration in µs (1000-5000). Smaller = less latency, more CPU and airtime.
alsa_period_us : ALSA period in µs. alsa_periods: number of periods in the ALSA buffer (2-3).
jitter_min_us  : smallest safety margin of the adaptive jitter buffer in µs.
name           : name announced on the network (default: the hostname).";

const UNIT: &str = "[Unit]
Description=AudioRelay - USB headset over the local network
After=network.target sound.target
Wants=network.target

[Service]
Type=simple
ExecStartPre=+/usr/local/bin/audiorelay tune
ExecStart=/usr/local/bin/audiorelay run
User=audiorelay
Group=audio
SupplementaryGroups=audio
Restart=always
RestartSec=2
Nice=-10
LimitRTPRIO=95
LimitMEMLOCK=infinity
AmbientCapabilities=CAP_SYS_NICE CAP_IPC_LOCK
RuntimeDirectory=audiorelay
RuntimeDirectoryMode=0755

[Install]
WantedBy=multi-user.target
";

pub const ROAM_UNIT_PATH: &str = "/etc/systemd/system/audiorelay-roam.service";

/// Runs as root next to the audio service: it only asks NetworkManager for
/// a Wi-Fi scan when the signal is weak (see `roam_watch`).
const ROAM_UNIT: &str = "[Unit]
Description=AudioRelay - moves to a closer Wi-Fi access point when the signal is weak
After=network.target NetworkManager.service

[Service]
Type=simple
ExecStart=/usr/local/bin/audiorelay roam
Restart=always
RestartSec=5
Nice=5

[Install]
WantedBy=multi-user.target
";

/// Signal under which the helper looks for a better access point, how
/// often, and how much better (dB) one must be.
const ROAM_BELOW_DBM: i32 = -60;
const ROAM_EVERY_S: u64 = 2;
const ROAM_GAIN_DB: i32 = 10;
/// A move is not followed by another one before this long.
const ROAM_REST_S: u64 = 8;
/// Same, when the beacons are followed.
const BEACON_REST_S: u64 = 4;

/// Extra interface that keeps a Realtek adapter powered (see `keep_awake`).
const AWAKE_IFACE: &str = crate::sysinfo::AWAKE_IFACE;
/// Time between two ARP requests (ms). Linux waits 1 s by default, and the
/// first request after a move is often lost: nothing left for the PC until
/// the second one.
const ARP_RETRY_MS: &str = "30";

/// The in-kernel Realtek drivers (rtw88) power the chip off as soon as it
/// has no access point, even between two access points: a move then costs a
/// full restart with a firmware upload, about 1 s over USB. A monitor
/// interface that is up makes the kernel count the adapter as in use, so
/// the chip stays on. It also receives the beacons of every access point on
/// the channel, which `beacons` reads.
fn keep_awake(iface: &str) -> bool {
    let _ = quiet("iw", &["dev", iface, "interface", "add", AWAKE_IFACE, "type", "monitor", "flags", "none"]);
    let _ = quiet("nmcli", &["device", "set", AWAKE_IFACE, "managed", "no"]);
    let ok = quiet("ip", &["link", "set", AWAKE_IFACE, "up"]);
    if !ok {
        let _ = quiet("iw", &["dev", AWAKE_IFACE, "del"]);
    }
    ok
}

fn needs_keep_awake(iface: &str) -> bool {
    std::fs::read_link(format!("/sys/class/net/{iface}/device/driver"))
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().starts_with("rtw")))
        .unwrap_or(false)
}

/// Kernel network settings that shorten the silence after a move.
fn tune_arp(iface: &str) {
    let set = |path: String, v: &str| {
        if std::fs::read_to_string(&path).is_ok_and(|t| t.trim() != v) {
            let _ = std::fs::write(&path, v);
        }
    };
    set(format!("/proc/sys/net/ipv4/neigh/{iface}/retrans_time_ms"), ARP_RETRY_MS);
    // With two Wi-Fi interfaces on one network, each answers only for its
    // own address (by default both answer for both).
    set(format!("/proc/sys/net/ipv4/conf/{iface}/arp_ignore"), "1");
}

#[derive(Debug, Clone, PartialEq)]
struct SeenAp {
    bssid: String,
    ssid: String,
    freq: u32,
    dbm: i32,
    age_ms: u64,
    associated: bool,
}

/// Parses `iw dev <iface> scan dump`.
fn parse_scan_dump(text: &str) -> Vec<SeenAp> {
    let mut v: Vec<SeenAp> = Vec::new();
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("BSS ") {
            let bssid = rest.chars().take(17).collect::<String>().to_lowercase();
            v.push(SeenAp { bssid, ssid: String::new(), freq: 0, dbm: -200, age_ms: u64::MAX, associated: rest.contains("associated") });
            continue;
        }
        let Some(ap) = v.last_mut() else { continue };
        let t = line.trim();
        if let Some(x) = t.strip_prefix("freq: ") {
            ap.freq = x.split('.').next().and_then(|n| n.trim().parse().ok()).unwrap_or(0);
        } else if let Some(x) = t.strip_prefix("signal: ") {
            ap.dbm = x.split_whitespace().next().and_then(|n| n.parse::<f32>().ok()).map(|f| f as i32).unwrap_or(-200);
        } else if let Some(x) = t.strip_prefix("last seen: ") {
            ap.age_ms = x.split_whitespace().next().and_then(|n| n.parse().ok()).unwrap_or(u64::MAX);
        } else if let Some(x) = t.strip_prefix("SSID: ") {
            ap.ssid = x.to_string();
        }
    }
    v
}

fn current_ap(iface: &str) -> Option<String> {
    let out = Command::new("iw").args(["dev", iface, "link"]).output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    text.lines().find_map(|l| l.trim().strip_prefix("Connected to ")).and_then(|r| r.split_whitespace().next()).map(|s| s.to_string())
}

/// Asks wpa_supplicant (over D-Bus, as NetworkManager does) to move to
/// another access point of the current network.
fn ask_roam(iface: &str, bssid: &str) -> Result<(), String> {
    let run = |args: &[&str]| -> Result<String, String> {
        let o = Command::new("busctl").args(args).output().map_err(|e| format!("busctl: {e}"))?;
        if o.status.success() {
            Ok(String::from_utf8_lossy(&o.stdout).trim().to_string())
        } else {
            Err(String::from_utf8_lossy(&o.stderr).trim().to_string())
        }
    };
    // Answer: o "/fi/w1/wpa_supplicant1/Interfaces/0"
    let path = run(&["--system", "call", "fi.w1.wpa_supplicant1", "/fi/w1/wpa_supplicant1", "fi.w1.wpa_supplicant1", "GetInterface", "s", iface])?;
    let path = path.split('"').nth(1).ok_or_else(|| format!("unexpected answer: {path}"))?.to_string();
    run(&["--system", "call", "fi.w1.wpa_supplicant1", &path, "fi.w1.wpa_supplicant1.Interface", "Roam", "s", bssid]).map(|_| ())
}

/// Asks for a move, waits for its end and logs it. Clears `awake_allowed`
/// when the adapter is left without any access point.
fn move_to(iface: &str, cur_dbm: i32, cur: &str, dbm: i32, bssid: &str, awake_allowed: &mut bool) {
    use std::time::{Duration, Instant};
    let what = format!("Wi-Fi: {cur_dbm} dBm on {cur}, {dbm} dBm seen on {bssid}");
    let asked = Instant::now();
    if let Err(e) = ask_roam(iface, bssid) {
        log(&format!("{what}: move refused ({e})"));
        return;
    }
    let mut now_ap = String::new();
    while asked.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(50));
        now_ap = current_ap(iface).unwrap_or_default();
        if now_ap.eq_ignore_ascii_case(bssid) {
            log(&format!("{what}: move asked, done in {} ms", asked.elapsed().as_millis()));
            return;
        }
    }
    log(&format!("{what}: move asked, but now on {}", if now_ap.is_empty() { "none" } else { &now_ap }));
    if now_ap.is_empty() && *awake_allowed && needs_keep_awake(iface) {
        log("Wi-Fi: no access point 5 s after a move; the adapter is not kept powered any more");
        *awake_allowed = false;
        let _ = quiet("iw", &["dev", AWAKE_IFACE, "del"]);
    }
}

/// `audiorelay roam`: on a mesh (several access points, one name) Linux
/// stays on the first access point until its signal is very bad, and the
/// sound breaks long before.
///
/// With a Realtek adapter the helper follows the beacons of all access
/// points (see `beacons`) and moves as soon as another one is clearly
/// better, before the link breaks. One scan of the current channel comes
/// just before the move: wpa_supplicant only moves to an access point it
/// has seen lately.
///
/// With other adapters, or if no beacon comes: while the signal is weak it scans the current channel only
/// (mesh access points usually share it; such a scan does not leave the
/// channel, so the sound goes on), reads the fresh signal of every access
/// point of the same network and asks for a move when one is clearly
/// better. When no other access point of the network is on this channel, it
/// asks NetworkManager for a full scan once a minute (a short gap in the
/// sound).
///
/// It also shortens the moves themselves: see `keep_awake` and `tune_arp`.
pub fn roam_watch() -> io::Result<()> {
    use std::time::{Duration, Instant};
    let mut last_look: Option<Instant> = None;
    let mut last_full: Option<Instant> = None;
    let mut last_move: Option<Instant> = None;
    let mut last_report: Option<Instant> = None;
    // Cleared if a move fails with the chip kept on: back to the driver's
    // own way until the next start.
    let mut awake_allowed = true;
    let mut listener: Option<Listener> = None;
    let mut signals = Signals::default();
    let mut last_beacon: Option<Instant> = None;
    let mut following = false;
    loop {
        // About a second on the beacons, then the slower work below.
        let until = Instant::now() + Duration::from_secs(1);
        while Instant::now() < until {
            std::thread::sleep(Duration::from_millis(100));
            let Some(l) = &listener else { continue };
            let now = Instant::now();
            let read = l.drain(|b| {
                last_beacon = Some(now);
                signals.add(b, now);
            });
            if read.is_err() {
                listener = None;
                continue;
            }
            if last_move.is_some_and(|t| t.elapsed().as_secs() < BEACON_REST_S) {
                continue;
            }
            let Some(iface) = crate::sysinfo::default_iface().filter(|i| needs_keep_awake(i)) else { continue };
            let Some(ap) = crate::sysinfo::access_point(&iface) else { continue };
            let Some((cur, best)) = signals.better(ap, now) else { continue };
            // Blocks until the scan ends.
            let _ = quiet("timeout", &["2", "iw", "dev", &iface, "scan", "freq", &best.freq.to_string()]);
            move_to(&iface, cur.dbm as i32, &cur.id(), best.dbm as i32, &best.id(), &mut awake_allowed);
            last_move = Some(Instant::now());
        }
        for i in crate::sysinfo::wireless_ifaces() {
            tune_arp(&i);
            // Again after the adapter was unplugged, hence in the loop.
            if awake_allowed && needs_keep_awake(&i) && !Path::new("/sys/class/net").join(AWAKE_IFACE).exists() {
                let ok = keep_awake(&i);
                log(&format!("Wi-Fi adapter {i} kept powered between access points: {}", if ok { "ok" } else { "failed" }));
                awake_allowed = ok;
                listener = None;
            }
        }
        if listener.is_none() && Path::new("/sys/class/net").join(AWAKE_IFACE).exists() {
            listener = Listener::open(AWAKE_IFACE).ok();
        }
        // The beacons do the work: no scan.
        if listener.is_some() && last_beacon.is_some_and(|t| t.elapsed().as_secs() < 5) {
            if !following {
                following = true;
                log("Wi-Fi: following the beacons of the access points, no scan needed");
            }
            continue;
        }
        let Some(iface) = crate::sysinfo::wifi_iface() else { continue };
        let li = crate::sysinfo::link_info();
        if li.link != audiorelay_core::proto::LINK_WIFI || li.dbm == 0 || li.dbm as i32 >= ROAM_BELOW_DBM {
            continue;
        }
        if last_look.is_some_and(|t| t.elapsed().as_secs() < ROAM_EVERY_S) || last_move.is_some_and(|t| t.elapsed().as_secs() < ROAM_REST_S) {
            continue;
        }
        last_look = Some(Instant::now());
        let dump = || Command::new("iw").args(["dev", &iface, "scan", "dump"]).output().map(|o| parse_scan_dump(&String::from_utf8_lossy(&o.stdout))).unwrap_or_default();
        let Some(cur) = dump().into_iter().find(|a| a.associated) else { continue };
        // Current channel only: the radio stays where the sound is.
        let _ = quiet("iw", &["dev", &iface, "scan", "trigger", "freq", &cur.freq.to_string()]);
        std::thread::sleep(Duration::from_millis(500));
        let seen = dump();
        let Some(cur) = seen.iter().find(|a| a.associated).cloned() else { continue };
        let mut others: Vec<&SeenAp> = seen.iter().filter(|a| !a.associated && a.ssid == cur.ssid && a.age_ms < 5_000).collect();
        others.sort_by(|a, b| b.dbm.cmp(&a.dbm));
        let best = others.first().copied();
        let report = last_report.is_none_or(|t| t.elapsed().as_secs() >= 20);
        match best.filter(|b| b.dbm >= cur.dbm + ROAM_GAIN_DB) {
            Some(b) => {
                move_to(&iface, cur.dbm, &cur.bssid, b.dbm, &b.bssid, &mut awake_allowed);
                last_move = Some(Instant::now());
                last_report = Some(Instant::now());
            }
            None => {
                if report {
                    last_report = Some(Instant::now());
                    let list = others.iter().take(6).map(|a| format!("{} {} dBm", a.bssid, a.dbm)).collect::<Vec<_>>().join(", ");
                    log(&format!("Wi-Fi weak ({} dBm on {}), nothing {ROAM_GAIN_DB} dB better on its channel: {}", cur.dbm, cur.bssid, if list.is_empty() { "no other access point seen".into() } else { list }));
                }
                // Other channels, rarely: this one interrupts the sound.
                // Not when this network has other access points here: a
                // mesh keeps one channel, there is nothing to find.
                if others.is_empty() && last_full.is_none_or(|t| t.elapsed().as_secs() >= 60) {
                    last_full = Some(Instant::now());
                    let _ = quiet("nmcli", &["device", "wifi", "rescan", "ifname", &iface]);
                }
            }
        }
    }
}

/// Writes and starts the roaming helper unit (root only). Also called at
/// every service start, so that an update done by an older version, which
/// does not know this unit, still gets it.
fn install_roam_unit() {
    if unsafe { libc::geteuid() } != 0 {
        return;
    }
    let same = std::fs::read_to_string(ROAM_UNIT_PATH).is_ok_and(|t| t == ROAM_UNIT);
    if !same {
        if std::fs::write(ROAM_UNIT_PATH, ROAM_UNIT).is_err() {
            return;
        }
        let _ = quiet("systemctl", &["daemon-reload"]);
        let _ = quiet("systemctl", &["enable", "audiorelay-roam"]);
    }
    // Restart: the binary may be new.
    let _ = quiet("systemctl", &["--no-block", "restart", "audiorelay-roam"]);
}

const NM_CONF: &str = "# Written by audiorelay install: Wi-Fi power saving adds latency spikes.
[connection]
wifi.powersave = 2
";

fn require_root() -> io::Result<()> {
    if unsafe { libc::geteuid() } != 0 {
        return Err(io::Error::other("cette commande doit être lancée avec sudo"));
    }
    // Whatever the shell uses: the service must be able to reach its files.
    unsafe { libc::umask(0o022) };
    Ok(())
}

fn run_cmd(cmd: &str, args: &[&str]) -> bool {
    match Command::new(cmd).args(args).status() {
        Ok(s) => s.success(),
        Err(_) => false,
    }
}

fn quiet(cmd: &str, args: &[&str]) -> bool {
    Command::new(cmd)
        .args(args)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Reads a line from the terminal without echo.
fn read_secret(prompt: &str) -> io::Result<String> {
    print!("{prompt}");
    io::stdout().flush()?;
    let fd = 0;
    let mut term: libc::termios = unsafe { std::mem::zeroed() };
    let is_tty = unsafe { libc::tcgetattr(fd, &mut term) } == 0;
    if is_tty {
        let mut t2 = term;
        t2.c_lflag &= !libc::ECHO;
        unsafe { libc::tcsetattr(fd, libc::TCSANOW, &t2) };
    }
    let mut line = String::new();
    let r = io::stdin().lock().read_line(&mut line);
    if is_tty {
        unsafe { libc::tcsetattr(fd, libc::TCSANOW, &term) };
        println!();
    }
    r?;
    Ok(line.trim_end_matches(['\r', '\n']).to_string())
}

fn ask_password() -> io::Result<String> {
    if let Ok(p) = std::env::var("AUDIORELAY_PASSWORD") {
        if !p.is_empty() {
            return Ok(p);
        }
    }
    loop {
        let a = read_secret("Choisissez le mot de passe AudioRelay (à retaper une fois sur chaque PC) : ")?;
        if a.chars().count() < 4 {
            println!("Au moins 4 caractères, s'il vous plaît.");
            continue;
        }
        let b = read_secret("Confirmez le mot de passe : ")?;
        if a == b {
            return Ok(a);
        }
        println!("Les deux saisies sont différentes, recommencez.");
    }
}

pub fn load_config() -> Config {
    Config::load(&conf_path())
}

fn save_config(c: &Config) -> io::Result<()> {
    let path = conf_path();
    std::fs::create_dir_all(conf_dir())?;
    std::fs::write(&path, c.to_text(CONF_HEADER))?;
    // Readable by the service user only. It owns the file: the service
    // runs with the audio group, not with the user's own group, so a
    // root:<group> file was unreadable and the key was never loaded.
    if nas::is_nas() {
        nas::chown(&path, nas::SERVICE_ID, nas::SERVICE_ID)?;
    } else {
        let _ = quiet("chown", &[SERVICE_USER, &path.to_string_lossy()]);
    }
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
}

fn defaults(c: &mut Config) {
    for (k, v) in [("packet_us", "2500"), ("alsa_period_us", "1000"), ("alsa_periods", "3"), ("jitter_min_us", "500"), ("port", "47800")] {
        if c.get(k).is_none() {
            c.set(k, v);
        }
    }
    if c.values.get("name").is_none() {
        c.set("name", "");
    }
}

pub fn password() -> io::Result<()> {
    require_root()?;
    let mut c = load_config();
    let p = ask_password()?;
    c.set("key", auth::key_to_hex(&auth::derive_key(&p)));
    defaults(&mut c);
    save_config(&c)?;
    let _ = quiet("systemctl", &["restart", "audiorelay"]);
    println!("Mot de passe enregistré. Tapez-le dans AudioRelay sur chaque PC (icône > Mot de passe).");
    Ok(())
}

/// Copies the running binary to its final place.
fn copy_binary() -> io::Result<()> {
    let me = std::env::current_exe()?;
    if me != Path::new(BIN_PATH) {
        if let Some(dir) = Path::new(BIN_PATH).parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = format!("{BIN_PATH}.new");
        std::fs::copy(&me, &tmp)?;
        std::fs::rename(&tmp, BIN_PATH)?;
    }
    let _ = quiet("chmod", &["0755", BIN_PATH]);
    println!("  ✓ binaire copié dans {BIN_PATH}");
    Ok(())
}

/// Configuration files, and the password on a first install.
fn configure() -> io::Result<()> {
    let mut c = load_config();
    defaults(&mut c);
    if c.get("key").is_none() {
        let p = ask_password()?;
        c.set("key", auth::key_to_hex(&auth::derive_key(&p)));
    } else {
        println!("  ✓ mot de passe déjà configuré (pour le changer : sudo audiorelay password)");
    }
    save_config(&c)?;
    let profiles = profiles_path();
    if !profiles.exists() {
        std::fs::write(&profiles, crate::cards::DEFAULT_PROFILES)?;
    }
    println!("  ✓ configuration dans {}", conf_dir().display());
    Ok(())
}

/// Synology NAS: see `nas`. Writes the binary, the configuration folder and
/// one systemd unit, nothing else.
fn install_nas() -> io::Result<()> {
    configure()?;
    if nas::load_drivers() {
        println!("  ✓ pilotes audio USB de DSM chargés (rechargés à chaque démarrage)");
    } else {
        println!("  ✗ pilote audio USB non chargé : le casque ne sera pas détecté");
    }
    std::fs::write(UNIT_PATH, nas::UNIT)?;
    run_cmd("systemctl", &["daemon-reload"]);
    if !run_cmd("systemctl", &["enable", "audiorelay"]) || !run_cmd("systemctl", &["restart", "audiorelay"]) {
        return Err(io::Error::other("le service n'a pas pu être démarré (systemctl)"));
    }
    println!("  ✓ service « audiorelay » activé et démarré");
    println!();
    println!("Terminé. État : {BIN_PATH} status    Journal : sudo journalctl -u audiorelay -n 50");
    println!("Si le pare-feu de DSM est actif, autorisez le port UDP {}.", load_config().get_or("port", 47800u16));
    Ok(())
}

fn uninstall_nas() {
    // Two calls: DSM's systemctl is too old for `disable --now`.
    let _ = quiet("systemctl", &["stop", "audiorelay"]);
    let _ = quiet("systemctl", &["disable", "audiorelay"]);
    for p in [UNIT_PATH, BIN_PATH] {
        let _ = std::fs::remove_file(p);
    }
    for d in [conf_dir(), Path::new("/run/audiorelay")] {
        let _ = std::fs::remove_dir_all(d);
    }
    let _ = quiet("systemctl", &["daemon-reload"]);
    println!("AudioRelay est désinstallé. Les pilotes audio partiront au prochain redémarrage du NAS.");
}

pub fn install() -> io::Result<()> {
    require_root()?;
    println!("Installation d'AudioRelay ({})", audiorelay_core::version_string());

    copy_binary()?;

    if nas::is_nas() {
        return install_nas();
    }

    // 2. Service user, member of `audio`.
    if !quiet("id", &[SERVICE_USER]) {
        if !run_cmd("useradd", &["--system", "--no-create-home", "--shell", "/usr/sbin/nologin", "--groups", "audio", SERVICE_USER]) {
            return Err(io::Error::other("useradd a échoué"));
        }
    } else {
        let _ = quiet("usermod", &["-aG", "audio", SERVICE_USER]);
    }
    println!("  ✓ utilisateur système « {SERVICE_USER} » dans le groupe audio");

    configure()?;

    // 4. Wi-Fi power saving off (persistent) and CPU governor.
    if Path::new("/etc/NetworkManager/conf.d").exists() {
        std::fs::write(NM_CONF_PATH, NM_CONF)?;
        let _ = quiet("systemctl", &["reload", "NetworkManager"]);
    }
    tune(false);
    println!("  ✓ économie d'énergie Wi-Fi désactivée, CPU en mode performance (réappliqué à chaque démarrage)");

    // 5. systemd service.
    std::fs::write(UNIT_PATH, UNIT)?;
    run_cmd("systemctl", &["daemon-reload"]);
    run_cmd("systemctl", &["enable", "audiorelay"]);
    run_cmd("systemctl", &["restart", "audiorelay"]);
    println!("  ✓ service systemd « audiorelay » activé et démarré");
    install_roam_unit();
    println!("  ✓ changement de borne Wi-Fi automatique quand le signal est faible");
    println!();
    println!("Terminé. État : audiorelay status    Journal : journalctl -u audiorelay -f");
    Ok(())
}

pub fn uninstall() -> io::Result<()> {
    require_root()?;
    if nas::is_nas() {
        uninstall_nas();
        return Ok(());
    }
    let _ = quiet("systemctl", &["disable", "--now", "audiorelay"]);
    let _ = quiet("systemctl", &["disable", "--now", "audiorelay-roam"]);
    let _ = quiet("iw", &["dev", AWAKE_IFACE, "del"]);
    for p in [UNIT_PATH, ROAM_UNIT_PATH, NM_CONF_PATH, BIN_PATH] {
        let _ = std::fs::remove_file(p);
    }
    let _ = std::fs::remove_dir_all(conf_dir());
    let _ = quiet("systemctl", &["daemon-reload"]);
    let _ = quiet("userdel", &[SERVICE_USER]);
    println!("AudioRelay est désinstallé.");
    Ok(())
}

/// Applied at every service start (as root): Wi-Fi power save off on all
/// wireless interfaces, CPU governor `performance`.
pub fn tune(verbose: bool) {
    if nas::is_nas() {
        return;
    }
    install_roam_unit();
    for iface in crate::sysinfo::wireless_ifaces() {
        let ok = quiet("iw", &["dev", &iface, "set", "power_save", "off"]) || quiet("iwconfig", &[&iface, "power", "off"]);
        if verbose {
            log(&format!("Wi-Fi power save off on {iface}: {}", if ok { "ok" } else { "failed" }));
        }
    }
    if let Ok(rd) = std::fs::read_dir("/sys/devices/system/cpu") {
        for e in rd.flatten() {
            let p = e.path().join("cpufreq/scaling_governor");
            if p.exists() {
                let _ = std::fs::write(&p, "performance");
            }
        }
    }
}

pub fn update() -> io::Result<()> {
    require_root()?;
    let url = format!("https://github.com/{REPO}/releases/latest/download/{ASSET}");
    let tmp = format!("{BIN_PATH}.download");
    println!("Téléchargement de {url}");
    if !run_cmd("curl", &["-fL", "--retry", "3", "-o", &tmp, &url]) {
        let _ = std::fs::remove_file(&tmp);
        return Err(io::Error::other("téléchargement impossible (curl)"));
    }
    let _ = quiet("chmod", &["0755", &tmp]);
    let out = Command::new(&tmp).arg("version").output()?;
    if !out.status.success() {
        let _ = std::fs::remove_file(&tmp);
        return Err(io::Error::other("le binaire téléchargé ne démarre pas"));
    }
    std::fs::rename(&tmp, BIN_PATH)?;
    println!("Nouvelle version : {}", String::from_utf8_lossy(&out.stdout).trim());
    // The unit may have changed between versions: rewrite it.
    if Path::new(UNIT_PATH).exists() {
        std::fs::write(UNIT_PATH, if nas::is_nas() { nas::UNIT } else { UNIT })?;
        run_cmd("systemctl", &["daemon-reload"]);
    }
    run_cmd("systemctl", &["restart", "audiorelay"]);
    if !nas::is_nas() {
        install_roam_unit();
    }
    println!("Service redémarré.");
    Ok(())
}

#[cfg(test)]
mod roam_tests {
    use super::*;

    #[test]
    fn parses_the_scan_dump() {
        let t = "BSS aa:bb:cc:dd:ee:01(on wlan0) -- associated\n\tlast seen: 120 ms ago\n\tfreq: 2417.0\n\tsignal: -67.00 dBm\n\tSSID: Home\nBSS AA:BB:CC:DD:EE:02(on wlan0)\n\tfreq: 2417\n\tsignal: -41.00 dBm\n\tlast seen: 800 ms ago\n\tSSID: Home\n";
        let v = parse_scan_dump(t);
        assert_eq!(v.len(), 2);
        assert_eq!(v[0], SeenAp { bssid: "aa:bb:cc:dd:ee:01".into(), ssid: "Home".into(), freq: 2417, dbm: -67, age_ms: 120, associated: true });
        assert_eq!((v[1].bssid.as_str(), v[1].dbm, v[1].age_ms, v[1].associated), ("aa:bb:cc:dd:ee:02", -41, 800, false));
    }
}
