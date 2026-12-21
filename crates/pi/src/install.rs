//! `audiorelay install | uninstall | update | tune | password`.

use crate::server::log;
use audiorelay_core::auth;
use audiorelay_core::config::Config;
use std::io::{self, BufRead, Write};
use std::path::Path;
use std::process::Command;

pub const BIN_PATH: &str = "/usr/local/bin/audiorelay";
pub const CONF_DIR: &str = "/etc/audiorelay";
pub const CONF_PATH: &str = "/etc/audiorelay/audiorelay.conf";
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

/// Signal under which a scan is asked for, and how often.
const ROAM_BELOW_DBM: i16 = -62;
const ROAM_EVERY_S: u64 = 12;

fn current_ap(iface: &str) -> Option<String> {
    let out = Command::new("iw").args(["dev", iface, "link"]).output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    text.lines().find_map(|l| l.trim().strip_prefix("Connected to ")).and_then(|r| r.split_whitespace().next()).map(|s| s.to_string())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SeenAp {
    signal: u32,
    chan: String,
    in_use: bool,
    bssid: String,
    ssid: String,
}

/// Parses `nmcli -t -e no -f SIGNAL,CHAN,IN-USE,BSSID,SSID device wifi list`
/// (the BSSID holds five colons, the SSID comes last and may hold more).
fn parse_wifi_list(text: &str) -> Vec<SeenAp> {
    text.lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split(':').collect();
            if f.len() < 10 {
                return None;
            }
            Some(SeenAp { signal: f[0].trim().parse().ok()?, chan: f[1].trim().to_string(), in_use: f[2].contains('*'), bssid: f[3..9].join(":"), ssid: f[9..].join(":") })
        })
        .collect()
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

/// `audiorelay roam`: on a mesh (several access points, one name) Linux
/// stays on the first access point until its signal is very bad, and the
/// sound breaks long before. A scan lets the system see the closer access
/// points and move to the best one, so one is asked for whenever the
/// signal is weak. Nothing happens while the signal is good: a scan costs
/// a short gap in the sound.
pub fn roam_watch() -> io::Result<()> {
    let mut last_scan: Option<std::time::Instant> = None;
    let mut ap = String::new();
    let mut no_nmcli = false;
    loop {
        std::thread::sleep(std::time::Duration::from_secs(2));
        let Some(iface) = crate::sysinfo::wireless_ifaces().into_iter().next() else { continue };
        let li = crate::sysinfo::link_info();
        if li.link != audiorelay_core::proto::LINK_WIFI || li.dbm == 0 {
            continue;
        }
        if let Some(now_ap) = current_ap(&iface) {
            if now_ap != ap {
                if !ap.is_empty() {
                    log(&format!("Wi-Fi: moved from access point {ap} to {now_ap}, signal now {} dBm", li.dbm));
                }
                ap = now_ap;
            }
        }
        if li.dbm >= ROAM_BELOW_DBM || last_scan.is_some_and(|t| t.elapsed().as_secs() < ROAM_EVERY_S) {
            continue;
        }
        last_scan = Some(std::time::Instant::now());
        let ok = quiet("nmcli", &["device", "wifi", "rescan", "ifname", &iface]);
        if !ok {
            if !no_nmcli {
                no_nmcli = true;
                log("Wi-Fi weak but the scan was refused (nmcli missing or busy); will keep trying quietly");
            }
            continue;
        }
        // Let the scan finish, then look at what it found.
        std::thread::sleep(std::time::Duration::from_secs(4));
        let out = Command::new("nmcli").args(["-t", "-e", "no", "-f", "SIGNAL,CHAN,IN-USE,BSSID,SSID", "device", "wifi", "list", "ifname", &iface, "--rescan", "no"]).output();
        let seen = out.map(|o| parse_wifi_list(&String::from_utf8_lossy(&o.stdout))).unwrap_or_default();
        let Some(cur) = seen.iter().find(|a| a.in_use).cloned() else {
            log(&format!("Wi-Fi weak ({} dBm on {ap}): scan done, but the current access point is not in the list ({} seen)", li.dbm, seen.len()));
            continue;
        };
        let mut same: Vec<&SeenAp> = seen.iter().filter(|a| a.ssid == cur.ssid && !a.in_use).collect();
        same.sort_by(|a, b| b.signal.cmp(&a.signal));
        let list = same.iter().map(|a| format!("{} {} % ch {}", a.bssid, a.signal, a.chan)).collect::<Vec<_>>().join(", ");
        log(&format!(
            "Wi-Fi weak ({} dBm, {} % on {} ch {}): other access points of the same network: {}",
            li.dbm,
            cur.signal,
            cur.bssid,
            cur.chan,
            if list.is_empty() { "none seen".into() } else { list }
        ));
        // Clearly better (12 points of signal, about 6 dB): go there. The
        // system rarely does it by itself before the signal is very bad.
        if let Some(best) = same.first().filter(|b| b.signal >= cur.signal + 12) {
            if current_ap(&iface).is_some_and(|a| !a.eq_ignore_ascii_case(&cur.bssid)) {
                continue; // it moved by itself meanwhile
            }
            match ask_roam(&iface, &best.bssid) {
                Ok(()) => log(&format!("Wi-Fi: asked to move to {} ({} % instead of {} %)", best.bssid, best.signal, cur.signal)),
                Err(e) => log(&format!("Wi-Fi: could not ask to move to {}: {e}", best.bssid)),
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
    Config::load(Path::new(CONF_PATH))
}

fn save_config(c: &Config) -> io::Result<()> {
    std::fs::create_dir_all(CONF_DIR)?;
    std::fs::write(CONF_PATH, c.to_text(CONF_HEADER))?;
    // Readable by the service user only. It owns the file: the service
    // runs with the audio group, not with the user's own group, so a
    // root:<group> file was unreadable and the key was never loaded.
    let _ = quiet("chown", &[SERVICE_USER, CONF_PATH]);
    let _ = quiet("chmod", &["0600", CONF_PATH]);
    Ok(())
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

pub fn install() -> io::Result<()> {
    require_root()?;
    println!("Installation d'AudioRelay ({})", audiorelay_core::version_string());

    // 1. Binary.
    let me = std::env::current_exe()?;
    if me != Path::new(BIN_PATH) {
        let tmp = format!("{BIN_PATH}.new");
        std::fs::copy(&me, &tmp)?;
        std::fs::rename(&tmp, BIN_PATH)?;
        let _ = quiet("chmod", &["0755", BIN_PATH]);
    }
    println!("  ✓ binaire copié dans {BIN_PATH}");

    // 2. Service user, member of `audio`.
    if !quiet("id", &[SERVICE_USER]) {
        if !run_cmd("useradd", &["--system", "--no-create-home", "--shell", "/usr/sbin/nologin", "--groups", "audio", SERVICE_USER]) {
            return Err(io::Error::other("useradd a échoué"));
        }
    } else {
        let _ = quiet("usermod", &["-aG", "audio", SERVICE_USER]);
    }
    println!("  ✓ utilisateur système « {SERVICE_USER} » dans le groupe audio");

    // 3. Configuration and password.
    let mut c = load_config();
    defaults(&mut c);
    if c.get("key").is_none() {
        let p = ask_password()?;
        c.set("key", auth::key_to_hex(&auth::derive_key(&p)));
    } else {
        println!("  ✓ mot de passe déjà configuré (pour le changer : sudo audiorelay password)");
    }
    save_config(&c)?;
    let profiles = Path::new(crate::cards::PROFILES_PATH);
    if !profiles.exists() {
        std::fs::write(profiles, crate::cards::DEFAULT_PROFILES)?;
    }
    println!("  ✓ configuration dans {CONF_DIR}");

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
    let _ = quiet("systemctl", &["disable", "--now", "audiorelay"]);
    let _ = quiet("systemctl", &["disable", "--now", "audiorelay-roam"]);
    for p in [UNIT_PATH, ROAM_UNIT_PATH, NM_CONF_PATH, BIN_PATH] {
        let _ = std::fs::remove_file(p);
    }
    let _ = std::fs::remove_dir_all(CONF_DIR);
    let _ = quiet("systemctl", &["daemon-reload"]);
    let _ = quiet("userdel", &[SERVICE_USER]);
    println!("AudioRelay est désinstallé.");
    Ok(())
}

/// Applied at every service start (as root): Wi-Fi power save off on all
/// wireless interfaces, CPU governor `performance`.
pub fn tune(verbose: bool) {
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
        std::fs::write(UNIT_PATH, UNIT)?;
        run_cmd("systemctl", &["daemon-reload"]);
    }
    run_cmd("systemctl", &["restart", "audiorelay"]);
    install_roam_unit();
    println!("Service redémarré.");
    Ok(())
}

#[cfg(test)]
mod roam_tests {
    use super::*;

    #[test]
    fn parses_the_wifi_list() {
        let t = "45:2: :AA:BB:CC:DD:EE:01:Home\n82:2:*:AA:BB:CC:DD:EE:02:Home\n30:11: :AA:BB:CC:DD:EE:03:Other: net\n";
        let v = parse_wifi_list(t);
        assert_eq!(v.len(), 3);
        assert_eq!(v[1], SeenAp { signal: 82, chan: "2".into(), in_use: true, bssid: "AA:BB:CC:DD:EE:02".into(), ssid: "Home".into() });
        assert_eq!(v[2].ssid, "Other: net");
    }
}
