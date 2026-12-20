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

const NM_CONF: &str = "# Written by audiorelay install: Wi-Fi power saving adds latency spikes.
[connection]
wifi.powersave = 2
";

fn require_root() -> io::Result<()> {
    if unsafe { libc::geteuid() } != 0 {
        return Err(io::Error::other(
            "cette commande doit être lancée avec sudo",
        ));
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
        let a = read_secret(
            "Choisissez le mot de passe AudioRelay (à retaper une fois sur chaque PC) : ",
        )?;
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
    // Readable by the service user only.
    let _ = quiet("chown", &[&format!("root:{SERVICE_USER}"), CONF_PATH]);
    let _ = quiet("chmod", &["0640", CONF_PATH]);
    Ok(())
}

fn defaults(c: &mut Config) {
    for (k, v) in [
        ("packet_us", "2500"),
        ("alsa_period_us", "1000"),
        ("alsa_periods", "3"),
        ("jitter_min_us", "500"),
        ("port", "47800"),
    ] {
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
    println!(
        "Mot de passe enregistré. Tapez-le dans AudioRelay sur chaque PC (icône > Mot de passe)."
    );
    Ok(())
}

pub fn install() -> io::Result<()> {
    require_root()?;
    println!(
        "Installation d'AudioRelay ({})",
        audiorelay_core::version_string()
    );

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
        if !run_cmd(
            "useradd",
            &[
                "--system",
                "--no-create-home",
                "--shell",
                "/usr/sbin/nologin",
                "--groups",
                "audio",
                SERVICE_USER,
            ],
        ) {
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
    println!();
    println!("Terminé. État : audiorelay status    Journal : journalctl -u audiorelay -f");
    Ok(())
}

pub fn uninstall() -> io::Result<()> {
    require_root()?;
    let _ = quiet("systemctl", &["disable", "--now", "audiorelay"]);
    for p in [UNIT_PATH, NM_CONF_PATH, BIN_PATH] {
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
    for iface in crate::sysinfo::wireless_ifaces() {
        let ok = quiet("iw", &["dev", &iface, "set", "power_save", "off"])
            || quiet("iwconfig", &[&iface, "power", "off"]);
        if verbose {
            log(&format!(
                "Wi-Fi power save off on {iface}: {}",
                if ok { "ok" } else { "failed" }
            ));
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
    println!(
        "Nouvelle version : {}",
        String::from_utf8_lossy(&out.stdout).trim()
    );
    // The unit may have changed between versions: rewrite it.
    if Path::new(UNIT_PATH).exists() {
        std::fs::write(UNIT_PATH, UNIT)?;
        run_cmd("systemctl", &["daemon-reload"]);
    }
    run_cmd("systemctl", &["restart", "audiorelay"]);
    println!("Service redémarré.");
    Ok(())
}
