//! AudioRelay for Windows: captures the "Game" and "Chat" virtual outputs,
//! streams them to the Raspberry Pi and plays the headset microphone into
//! the virtual microphone.

#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
mod app;
#[cfg(windows)]
mod audio;
#[cfg(windows)]
mod devices;
#[cfg(windows)]
mod local;
#[cfg(windows)]
mod settings;
#[cfg(windows)]
mod ui;
#[cfg(windows)]
mod util;

#[cfg(windows)]
fn main() {
    app::main();
}

#[cfg(not(windows))]
fn main() {
    eprintln!("AudioRelay.exe only runs on Windows.");
    std::process::exit(1);
}
