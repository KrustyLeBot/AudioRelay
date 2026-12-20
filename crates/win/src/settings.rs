//! Per-user settings (%APPDATA%\AudioRelay\config.ini) and autostart.

use crate::util::{app_dir, log, wide};
use audiorelay_core::auth::{self, Key};
use audiorelay_core::config::Config;
use windows::core::PCWSTR;
use windows::Win32::System::Registry::*;

const HEADER: &str =
    "AudioRelay (Windows). Edited by the app; safe to edit by hand when it is closed.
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
        if cfg
            .get("client_id")
            .and_then(|v| v.parse::<u64>().ok())
            .is_none()
        {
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
const RUN_VALUE: &str = "AudioRelay";

fn open_run(write: bool) -> Option<HKEY> {
    let mut h = HKEY::default();
    let access = if write {
        KEY_SET_VALUE | KEY_QUERY_VALUE
    } else {
        KEY_QUERY_VALUE
    };
    let sub = wide(RUN_KEY);
    let r = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(sub.as_ptr()),
            Some(0),
            access,
            &mut h,
        )
    };
    r.is_ok().then_some(h)
}

pub fn autostart_enabled() -> bool {
    let Some(h) = open_run(false) else {
        return false;
    };
    let name = wide(RUN_VALUE);
    let r = unsafe { RegQueryValueExW(h, PCWSTR(name.as_ptr()), None, None, None, None) };
    unsafe {
        let _ = RegCloseKey(h);
    }
    r.is_ok()
}

pub fn set_autostart(on: bool) {
    let Some(h) = open_run(true) else { return };
    let name = wide(RUN_VALUE);
    unsafe {
        if on {
            let exe = std::env::current_exe()
                .map(|p| p.display().to_string())
                .unwrap_or_default();
            let value = format!("\"{exe}\"");
            let mut data: Vec<u8> = value
                .encode_utf16()
                .chain(std::iter::once(0))
                .flat_map(|c| c.to_le_bytes())
                .collect();
            data.shrink_to_fit();
            let _ = RegSetValueExW(h, PCWSTR(name.as_ptr()), Some(0), REG_SZ, Some(&data));
        } else {
            let _ = RegDeleteValueW(h, PCWSTR(name.as_ptr()));
        }
        let _ = RegCloseKey(h);
    }
}
