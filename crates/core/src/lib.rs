//! Code shared by the AudioRelay Windows client and Raspberry Pi server.

pub mod auth;
pub mod client;
pub mod clock;
pub mod config;
pub mod discovery;
pub mod jitter;
pub mod lag;
pub mod mix;
pub mod proto;
pub mod server;
pub mod spsc;
pub mod stats;

/// Build number, injected by CI (`AUDIORELAY_BUILD` = workflow run number).
pub const BUILD: u32 = match option_env!("AUDIORELAY_BUILD") {
    Some(s) => parse_u32(s),
    None => 0,
};

const fn parse_u32(s: &str) -> u32 {
    let b = s.as_bytes();
    let mut i = 0;
    let mut v: u32 = 0;
    while i < b.len() {
        let d = b[i];
        if d < b'0' || d > b'9' {
            return 0;
        }
        v = v * 10 + (d - b'0') as u32;
        i += 1;
    }
    v
}

/// Human-readable version, e.g. "build 42" or "dev".
pub fn version_string() -> String {
    if BUILD == 0 {
        "dev".to_string()
    } else {
        format!("build {BUILD}")
    }
}
