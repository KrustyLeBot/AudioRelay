//! Per-user settings (%APPDATA%\AudioRelay\config.ini) and autostart.

use crate::util::{app_dir, log, wide};
use audiorelay_core::auth::{self, Key};
use audiorelay_core::config::Config;
use windows::core::PCWSTR;
use windows::Win32::System::Registry::*;

const HEADER: &str = "AudioRelay (Windows). Edited by the app; safe to edit by hand when it is closed.
server: optional fixed address of the Pi (empty = automatic discovery)
local_mode: 1 = when the headset is plugged into this PC, play there directly (no network)
local_device: words in the headset's Windows name, comma-separated";

pub struct Settings {
    pub cfg: Config,
}

impl Settings {
    pub fn path() -> std::path::PathBuf {
        app_dir().join("config.ini")
    }

    pub fn exists() -> bool {
        Self::path().exists()
    }

    pub fn load() -> Settings {
        let mut cfg = Config::load(&Self::path());
        if cfg.get("client_id").and_then(|v| v.parse::<u64>().ok()).is_none() {
            cfg.set("client_id", audiorelay_core::client::new_client_id());
        }
        if cfg.values.get("server").is_none() {
            cfg.set("server", "");
        }
        if cfg.values.get("local_mode").is_none() {
            cfg.set("local_mode", "1");
        }
        if cfg.get("local_device").is_none() {
            cfg.set("local_device", "arctis");
        }
        Settings { cfg }
    }

    pub fn save(&self) {
        if let Err(e) = std::fs::write(Self::path(), self.cfg.to_text(HEADER)) {
            log(&format!("Cannot save settings: {e}"));
        }
    }

    pub fn local_mode(&self) -> bool {
        self.cfg.get_bool("local_mode", true)
    }

    pub fn local_device(&self) -> String {
        self.cfg.get("local_device").unwrap_or("arctis").to_string()
    }

    pub fn client_id(&self) -> u64 {
        self.cfg.get_or("client_id", 1u64)
    }

    pub fn key(&self) -> Option<Key> {
        self.cfg.get("key").and_then(auth::key_from_hex)
    }

    pub fn set_password(&mut self, password: &str) -> Key {
        let k = auth::derive_key(password);
        self.cfg.set("key", auth::key_to_hex(&k));
        self.save();
        k
    }
}

const RUN_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
/// Where Windows (Task Manager > Startup apps) keeps its own on/off switch
/// for the Run entries. Not documented: an odd first byte means "off".
const APPROVED_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\StartupApproved\\Run";
const RUN_VALUE: &str = "AudioRelay";

fn open_key(path: &str, write: bool) -> Option<HKEY> {
    let mut h = HKEY::default();
    let access = if write { KEY_SET_VALUE | KEY_QUERY_VALUE } else { KEY_QUERY_VALUE };
    let sub = wide(path);
    let r = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, PCWSTR(sub.as_ptr()), Some(0), access, &mut h) };
    r.is_ok().then_some(h)
}

/// Our value under `path`, as raw bytes.
fn read_value(path: &str) -> Option<Vec<u8>> {
    let h = open_key(path, false)?;
    let name = wide(RUN_VALUE);
    let mut buf = vec![0u8; 4096];
    let mut len = buf.len() as u32;
    let r = unsafe { RegQueryValueExW(h, PCWSTR(name.as_ptr()), None, None, Some(buf.as_mut_ptr()), Some(&mut len)) };
    unsafe {
        let _ = RegCloseKey(h);
    }
    r.is_ok().then(|| {
        buf.truncate(len as usize);
        buf
    })
}

fn delete_value(path: &str) {
    let Some(h) = open_key(path, true) else { return };
    let name = wide(RUN_VALUE);
    unsafe {
        let _ = RegDeleteValueW(h, PCWSTR(name.as_ptr()));
        let _ = RegCloseKey(h);
    }
}

fn text_of(bytes: &[u8]) -> String {
    let units: Vec<u16> = bytes.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).take_while(|&c| c != 0).collect();
    String::from_utf16_lossy(&units)
}

fn switched_off(approved: &[u8]) -> bool {
    approved.first().is_some_and(|b| b & 1 == 1)
}

fn run_command() -> Option<String> {
    read_value(RUN_KEY).map(|b| text_of(&b))
}

fn own_command() -> String {
    format!("\"{}\"", std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_default())
}

/// True when Windows will really start the app at logon.
pub fn autostart_enabled() -> bool {
    run_command().is_some() && !read_value(APPROVED_KEY).is_some_and(|b| switched_off(&b))
}

pub fn set_autostart(on: bool) {
    if !on {
        delete_value(RUN_KEY);
        log("Autostart: off");
        return;
    }
    let Some(h) = open_key(RUN_KEY, true) else {
        log("Autostart: cannot open the Run key");
        return;
    };
    let name = wide(RUN_VALUE);
    let cmd = own_command();
    let data: Vec<u8> = cmd.encode_utf16().chain(std::iter::once(0)).flat_map(|c| c.to_le_bytes()).collect();
    let r = unsafe { RegSetValueExW(h, PCWSTR(name.as_ptr()), Some(0), REG_SZ, Some(&data)) };
    unsafe {
        let _ = RegCloseKey(h);
    }
    // Without a switch of its own, Windows takes the entry as enabled.
    delete_value(APPROVED_KEY);
    log(&format!("Autostart: on, {cmd} ({})", if r.is_ok() { "ok" } else { "refused" }));
}

/// At every start: the logon entry must name this exe (it may have been
/// moved since). Returns true when something was repaired.
///
/// An entry switched off in Windows is switched on again once only: older
/// versions showed « Démarrage automatique » as checked all the same. After
/// that the choice made in Windows is respected, and the menu shows it.
pub fn repair_autostart(cfg: &mut Config) -> bool {
    let first = cfg.get("autostart_checked").is_none();
    cfg.set("autostart_checked", "1");
    let Some(cmd) = run_command() else {
        log("Autostart: off");
        return false;
    };
    let off = read_value(APPROVED_KEY).is_some_and(|b| switched_off(&b));
    let moved = !cmd.eq_ignore_ascii_case(&own_command());
    log(&format!("Autostart: {cmd}{}{}", if moved { ", not this exe" } else { "" }, if off { ", switched off in Windows" } else { "" }));
    if off && !first {
        return false;
    }
    if off || moved {
        set_autostart(true);
    }
    off || moved
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_windows_switch() {
        assert!(!switched_off(&[2, 0, 0, 0]));
        assert!(!switched_off(&[6, 0, 0, 0]));
        assert!(switched_off(&[3, 0, 0, 0, 1, 2]));
        assert!(switched_off(&[1, 0, 0, 0, 1, 2]));
        assert!(!switched_off(&[]));
    }

    #[test]
    fn decodes_registry_text() {
        let b: Vec<u8> = "\"C:\\é.exe\"\0junk".encode_utf16().flat_map(|c| c.to_le_bytes()).collect();
        assert_eq!(text_of(&b), "\"C:\\é.exe\"");
    }
}
