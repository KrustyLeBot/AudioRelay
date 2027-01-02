//! Synology NAS support (DSM 7), installed over SSH without Package Center.
//!
//! What differs from a Raspberry Pi:
//! - DSM ships the USB audio drivers in `/lib/modules` but never loads them;
//! - there is no `useradd`, and the accounts belong to DSM: the service runs
//!   under a numeric id that exists nowhere else;
//! - its systemd (219) predates `AmbientCapabilities` and the `+` prefix;
//! - it is wired and holds data: no Wi-Fi helper, no CPU governor change, and
//!   every file written is listed in `install::uninstall_nas`.
//!
//! `audiorelay nas-run` is the service: a small root process that loads the
//! drivers and gives the sound devices to the service id, and a child without
//! any privilege (`audiorelay run`) that talks to the network.

use crate::server::log;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

/// User and group id of the service. Far from DSM's own accounts (from 1024)
/// and from the ids of directory accounts.
pub const SERVICE_ID: u32 = 47_800;

pub const UNIT: &str = "[Unit]
Description=AudioRelay - USB headset over the local network
After=network.target

[Service]
Type=simple
ExecStart=/usr/local/bin/audiorelay nas-run
Restart=always
RestartSec=2

[Install]
WantedBy=multi-user.target
";

/// Drivers in loading order, each after the ones it needs. Some kernels have
/// a few of them built in: a missing file is not an error.
const MODULES: [&str; 9] =
    ["soundcore", "snd", "snd-timer", "snd-pcm", "snd-hwdep", "snd-seq-device", "snd-rawmidi", "snd-usbmidi-lib", "snd-usb-audio"];

/// Measured on a DS218play: the USB driver is held up for up to 4 ms at
/// times (192 frames gone between two loops), and 5 periods still underran.
/// The kernel keeps at most 8 USB transfers in flight.
const PERIODS: u32 = 6;
pub const MAX_EXTRA_PERIODS: u32 = 2;
pub const MIC_PERIODS: u32 = 16;

/// Output buffer for the configured value. 3 is what the first versions
/// wrote in every configuration file, not a choice.
pub fn output_periods(configured: u32) -> u32 {
    if configured == 0 || configured == 3 { PERIODS } else { configured.clamp(2, 8) }
}

pub fn is_nas() -> bool {
    Path::new("/etc.defaults/synoinfo.conf").exists() || Path::new("/etc/synoinfo.conf").exists()
}

/// Name announced on the network. Not the bare hostname: DSM already answers
/// for `<hostname>.local`.
pub fn network_name(hostname: &str) -> String {
    let h: String = hostname.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).take(40).collect();
    format!("audiorelay-{}", h.trim_matches('-'))
}

fn is_loaded(proc_modules: &str, module: &str) -> bool {
    let name = module.replace('-', "_");
    proc_modules.lines().any(|l| l.split_whitespace().next() == Some(name.as_str()))
}

/// Loads the USB audio drivers that came with this version of DSM. False if
/// USB audio is still not available.
pub fn load_drivers() -> bool {
    for m in MODULES {
        let file = format!("/lib/modules/{m}.ko");
        let loaded = std::fs::read_to_string("/proc/modules").unwrap_or_default();
        if is_loaded(&loaded, m) || !Path::new(&file).exists() {
            continue;
        }
        // Full path first: a service may get a PATH without /sbin.
        let out = Command::new("/sbin/insmod").arg(&file).output().or_else(|_| Command::new("insmod").arg(&file).output());
        match out {
            Ok(o) if o.status.success() => log(&format!("Driver loaded: {m}")),
            Ok(o) => log(&format!("Driver {m} not loaded: {}", String::from_utf8_lossy(&o.stderr).trim())),
            Err(e) => log(&format!("Driver {m} not loaded: insmod: {e}")),
        }
    }
    let ok = Path::new("/sys/bus/usb/drivers/snd-usb-audio").exists();
    if !ok {
        log("The USB audio driver (snd-usb-audio) is not loaded: no headset will be found");
    }
    ok
}

pub fn chown(path: &Path, uid: u32, gid: u32) -> io::Result<()> {
    std::os::unix::fs::chown(path, Some(uid), Some(gid))
}

fn sound_nodes(dir: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|rd| rd.flatten().map(|e| e.path()).collect())
        .unwrap_or_default();
    v.retain(|p| p.file_name().is_some_and(|n| n.as_bytes().starts_with(b"pcm") || n.as_bytes().starts_with(b"control")));
    v.sort();
    v
}

/// Opens the sound devices to the service group; the owner stays root.
fn share_nodes(nodes: &[PathBuf], gid: u32) {
    for p in nodes {
        let Ok(m) = std::fs::metadata(p) else { continue };
        if m.gid() == gid && m.mode() & 0o777 == 0o660 {
            continue;
        }
        let r = chown(p, m.uid(), gid).and_then(|_| std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o660)));
        if let Err(e) = r {
            log(&format!("Cannot share {}: {e}", p.display()));
        }
    }
}

/// Limits inherited by the child: real-time threads, locked memory.
fn raise_limits() {
    let set = |what, v: libc::rlim_t| unsafe {
        let l = libc::rlimit { rlim_cur: v, rlim_max: v };
        if libc::setrlimit(what, &l) != 0 {
            log(&format!("Note: setrlimit: {}", io::Error::last_os_error()));
        }
    };
    set(libc::RLIMIT_RTPRIO, 95);
    set(libc::RLIMIT_MEMLOCK, libc::RLIM_INFINITY);
}

/// The service. Ends when the child does; systemd then starts it again.
pub fn run(extra: &[String]) -> io::Result<()> {
    load_drivers();
    raise_limits();
    let run_dir = Path::new("/run/audiorelay");
    std::fs::create_dir_all(run_dir)?;
    std::fs::set_permissions(run_dir, std::fs::Permissions::from_mode(0o755))?;
    chown(run_dir, SERVICE_ID, SERVICE_ID)?;

    let snd = Path::new("/dev/snd");
    let mut nodes = sound_nodes(snd);
    share_nodes(&nodes, SERVICE_ID);

    let mut cmd = Command::new(std::env::current_exe()?);
    // With `uid`, std also drops the supplementary groups.
    cmd.arg("run").args(extra).current_dir("/").uid(SERVICE_ID).gid(SERVICE_ID);
    unsafe {
        cmd.pre_exec(|| {
            // Never outlives this process.
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            Ok(())
        });
    }
    let mut child = cmd.spawn()?;
    loop {
        if let Some(st) = child.try_wait()? {
            return Err(io::Error::other(format!("the audio process stopped ({st})")));
        }
        std::thread::sleep(Duration::from_millis(300));
        // A dongle was plugged in: wait until all its devices are there, so
        // that the service never sees half a headset.
        let now = sound_nodes(snd);
        if now == nodes {
            share_nodes(&nodes, SERVICE_ID);
        }
        nodes = now;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loaded_modules() {
        let t = "snd_usb_audio 139264 0 - Live 0x0 (O)\nsnd_pcm 86016 1 snd_usb_audio, Live 0x0\n";
        assert!(is_loaded(t, "snd-usb-audio") && is_loaded(t, "snd-pcm"));
        assert!(!is_loaded(t, "snd"));
    }

    #[test]
    fn name_is_a_valid_host_label() {
        assert_eq!(network_name("My_NAS"), "audiorelay-My-NAS");
    }

    #[test]
    fn only_sound_devices_are_shared() {
        let dir = std::env::temp_dir().join(format!("ar-snd-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for n in ["pcmC0D1p", "controlC0", "pcmC0D0c", "timer"] {
            std::fs::write(dir.join(n), "").unwrap();
        }
        let nodes = sound_nodes(&dir);
        // Our own group: allowed without root.
        share_nodes(&nodes, unsafe { libc::getegid() });
        let mode = |n: &str| std::fs::metadata(dir.join(n)).unwrap().mode() & 0o777;
        let modes = (mode("pcmC0D1p"), mode("controlC0"));
        let names: Vec<_> = nodes.iter().map(|p| p.file_name().unwrap().to_string_lossy().to_string()).collect();
        std::fs::remove_dir_all(&dir).ok();
        assert_eq!(names, ["controlC0", "pcmC0D0c", "pcmC0D1p"]);
        assert_eq!(modes, (0o660, 0o660));
    }
}
