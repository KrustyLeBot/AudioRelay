//! Clock, logging and small Win32 helpers.

use std::io::Write;
use std::sync::{Mutex, OnceLock};
use windows::core::HSTRING;
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};

fn qpc_freq() -> u64 {
    static F: OnceLock<u64> = OnceLock::new();
    *F.get_or_init(|| {
        let mut f = 0i64;
        unsafe {
            let _ = QueryPerformanceFrequency(&mut f);
        }
        f.max(1) as u64
    })
}

/// Monotonic clock in µs, on the same base as WASAPI's QPC positions
/// (`u64QPCPosition / 10`).
pub fn now_us() -> u64 {
    let mut c = 0i64;
    unsafe {
        let _ = QueryPerformanceCounter(&mut c);
    }
    let f = qpc_freq();
    let c = c as u64;
    (c / f) * 1_000_000 + (c % f) * 1_000_000 / f
}

pub fn app_dir() -> std::path::PathBuf {
    let base = std::env::var_os("APPDATA").map(std::path::PathBuf::from).unwrap_or_else(std::env::temp_dir);
    let d = base.join("AudioRelay");
    let _ = std::fs::create_dir_all(&d);
    d
}

static LOG: OnceLock<Mutex<Option<std::fs::File>>> = OnceLock::new();

pub fn init_log(name: &str) {
    let path = app_dir().join(format!("{name}.log"));
    // Keep the logs of the three previous runs, start a fresh one: after a
    // hang the interesting run is often two restarts back.
    let old = |n: u32| app_dir().join(if n == 1 { format!("{name}.old.log") } else { format!("{name}.old{n}.log") });
    let _ = std::fs::rename(old(2), old(3));
    let _ = std::fs::rename(old(1), old(2));
    let _ = std::fs::rename(&path, old(1));
    let f = std::fs::OpenOptions::new().create(true).write(true).truncate(true).open(path).ok();
    let _ = LOG.set(Mutex::new(f));
}

pub fn log(msg: &str) {
    let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    let line = format!(
        "[{}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}] {msg}\n",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond, t.wMilliseconds
    );
    if let Some(m) = LOG.get() {
        if let Ok(mut g) = m.lock() {
            if let Some(f) = g.as_mut() {
                let _ = f.write_all(line.as_bytes());
            }
        }
    }
}

pub fn wide(s: &str) -> HSTRING {
    HSTRING::from(s)
}

/// Copies `s` into a fixed UTF-16 buffer (truncated, NUL-terminated).
pub fn fill_wide(dst: &mut [u16], s: &str) {
    let mut i = 0;
    for c in s.encode_utf16() {
        if i + 1 >= dst.len() {
            break;
        }
        dst[i] = c;
        i += 1;
    }
    dst[i] = 0;
}
