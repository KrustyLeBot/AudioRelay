//! Startup, threads and the glue between network, audio and the tray UI.

use crate::audio;
use crate::devices;
use crate::settings::{self, Settings};
use crate::ui;
use crate::util::{log, now_us, wide};
use audiorelay_core::client::{self, ClientConfig, Handler, Link, State};
use audiorelay_core::discovery::{self, Discovery};
use audiorelay_core::proto::{self, AudioHeader, Stats};
use audiorelay_core::spsc;
use std::net::UdpSocket;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
use windows::Win32::System::Threading::CreateMutexW;

pub const REPO: &str = "KrustyLeBot/AudioRelay";
pub const VB_CABLE_URL: &str = "https://vb-audio.com/Cable/";

#[derive(Default)]
pub struct UiState {
    pub state: Option<State>,
    pub stats: Option<Stats>,
    pub stats_at: u64,
    pub discovered: Option<String>,
}

pub struct App {
    pub ui: Mutex<UiState>,
    pub audio: Arc<audio::Shared>,
    pub link: Arc<Link>,
    pub settings: Mutex<Settings>,
    #[allow(dead_code)]
    pub stop: Arc<AtomicBool>,
    #[allow(dead_code)]
    pub first_run: bool,
}

impl App {
    pub fn latency_ms(&self) -> Option<f64> {
        let u = self.ui.lock().unwrap();
        let s = u.stats.as_ref()?;
        if s.samples == 0 || now_us().saturating_sub(u.stats_at) > 2_000_000 {
            return None;
        }
        Some((s.latency_avg_us + s.capture_us) as f64 / 1000.0)
    }
}

struct NetHandler {
    app: Arc<App>,
    mic: spsc::Producer,
}

impl Handler for NetHandler {
    fn on_mic(&mut self, h: &AudioHeader, payload: &[u8], arrival: u64) {
        let Some(slot) = self.mic.slot() else { return };
        let mut w = proto::Writer::new(&mut slot.data);
        w.header(proto::Kind::Mic, 0)
            .u32(h.seq)
            .u64(h.capture_ts)
            .u16(h.send_offset_us)
            .u8(h.codec)
            .u8(h.channels)
            .u16(h.frames)
            .u32(h.sample_rate);
        let n = w.len();
        if n + payload.len() > slot.data.len() {
            return;
        }
        slot.data[n..n + payload.len()].copy_from_slice(payload);
        slot.len = n + payload.len();
        slot.arrival = arrival;
        self.mic.commit();
    }

    fn on_stats(&mut self, s: Stats) {
        let mut u = self.app.ui.lock().unwrap();
        u.stats = Some(s);
        u.stats_at = now_us();
    }

    fn on_state(&mut self, s: &State) {
        log(&format!("State: {s:?}"));
        if let State::Connected { addr, .. } = s {
            set_qos(&self.app.link.sock, *addr);
        }
        let mut u = self.app.ui.lock().unwrap();
        u.state = Some(s.clone());
        if !s.is_connected() {
            u.stats = None;
        }
    }
}

/// Asks Windows to tag our packets as voice (DSCP / WMM AC_VO).
fn set_qos(sock: &UdpSocket, dest: std::net::SocketAddrV4) {
    use std::os::windows::io::AsRawSocket;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::NetworkManagement::QoS::*;
    use windows::Win32::Networking::WinSock::{AF_INET, IN_ADDR, IN_ADDR_0, SOCKADDR, SOCKADDR_IN, SOCKET};
    static HANDLE_CELL: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    unsafe {
        let h = *HANDLE_CELL.get_or_init(|| {
            let v = QOS_VERSION { MajorVersion: 1, MinorVersion: 0 };
            let mut h = HANDLE::default();
            if QOSCreateHandle(&v, &mut h).as_bool() {
                h.0 as usize
            } else {
                0
            }
        });
        if h == 0 {
            return;
        }
        let addr = SOCKADDR_IN {
            sin_family: AF_INET,
            sin_port: dest.port().to_be(),
            sin_addr: IN_ADDR { S_un: IN_ADDR_0 { S_addr: u32::from_ne_bytes(dest.ip().octets()) } },
            sin_zero: [0; 8],
        };
        let mut flow = 0u32;
        let ok = QOSAddSocketToFlow(
            HANDLE(h as *mut _),
            SOCKET(sock.as_raw_socket() as usize),
            Some(&addr as *const SOCKADDR_IN as *const SOCKADDR),
            QOSTrafficTypeVoice,
            Some(QOS_NON_ADAPTIVE_FLOW),
            &mut flow,
        );
        log(&format!("QoS voice flow: {}", if ok.as_bool() { "ok" } else { "refused" }));
    }
}

fn run_elevated_setup() -> bool {
    use windows::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject};
    use windows::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW};
    use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;
    let exe = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_default();
    let (verb, file, params) = (wide("runas"), wide(&exe), wide("--setup-devices"));
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: PCWSTR(verb.as_ptr()),
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: PCWSTR(params.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    unsafe {
        if ShellExecuteExW(&mut info).is_err() {
            log("Elevated setup cancelled");
            return false;
        }
        let _ = WaitForSingleObject(info.hProcess, 30_000);
        let mut code = 1u32;
        let _ = GetExitCodeProcess(info.hProcess, &mut code);
        let _ = windows::Win32::Foundation::CloseHandle(info.hProcess);
        code == 0
    }
}

/// Renames the cables once (one UAC prompt). Returns true when done.
pub fn ensure_device_names(app: &App) -> bool {
    let needs = devices::list().iter().any(|e| devices::classify(e).is_some_and(|r| e.desc != r.new_name()));
    if !needs {
        return true;
    }
    let ok = run_elevated_setup();
    let mut s = app.settings.lock().unwrap();
    s.cfg.set("devices_renamed", if ok { "1" } else { "0" });
    s.save();
    ok
}

pub fn main() {
    let args: Vec<String> = std::env::args().collect();
    let elevated_setup = args.iter().any(|a| a == "--setup-devices");
    crate::util::init_log(if elevated_setup { "audiorelay-setup" } else { "audiorelay" });
    log(&format!("AudioRelay {} starting, args {:?}", audiorelay_core::version_string(), &args[1..]));

    if elevated_setup {
        unsafe {
            let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
        }
        let n = devices::rename_all();
        log(&format!("Elevated setup renamed {n} endpoints"));
        std::process::exit(0);
    }

    // Single instance (after an update the old one may still be exiting).
    let name = wide("Local\\AudioRelay.SingleInstance");
    let mut tries = if args.iter().any(|a| a == "--after-update") { 50 } else { 1 };
    let _mutex = loop {
        let m = unsafe { CreateMutexW(None, true, PCWSTR(name.as_ptr())) };
        let exists = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
        if !exists {
            break m;
        }
        tries -= 1;
        if tries <= 0 {
            ui::message_box("AudioRelay est déjà lancé (icône près de l'horloge).", false);
            return;
        }
        drop(m);
        std::thread::sleep(std::time::Duration::from_millis(100));
    };
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }

    let first_run = !Settings::exists();
    let settings = Settings::load();
    settings.save();
    if first_run {
        settings::set_autostart(true);
    }

    let sock = match UdpSocket::bind(("0.0.0.0", 0)) {
        Ok(s) => s,
        Err(e) => {
            ui::message_box(&format!("AudioRelay ne peut pas ouvrir de connexion réseau : {e}"), true);
            return;
        }
    };
    let link = Link::new(sock.try_clone().expect("socket clone"), settings.key());
    let stop = Arc::new(AtomicBool::new(false));
    let audio = Arc::new(audio::Shared {
        link: link.clone(),
        stop: AtomicBool::new(false),
        status: Mutex::new(audio::AudioStatus::default()),
        mic_rate: AtomicU32::new(proto::SAMPLE_RATE),
    });
    let manual = settings.cfg.get("server").and_then(discovery::parse_manual);
    let client_id = settings.client_id();
    let app = Arc::new(App {
        ui: Mutex::new(UiState::default()),
        audio: audio.clone(),
        link: link.clone(),
        settings: Mutex::new(settings),
        stop: stop.clone(),
        first_run,
    });

    let (mic_tx, mic_rx) = spsc::channel(128);

    // Network.
    {
        let app2 = app.clone();
        let link = link.clone();
        let stop = stop.clone();
        std::thread::Builder::new()
            .name("net".into())
            .spawn(move || {
                let disc = Discovery::start();
                let host = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "PC".into());
                let cfg = ClientConfig { client_id, name: host, manual };
                let mut h = NetHandler { app: app2.clone(), mic: mic_tx };
                let app3 = app2.clone();
                client::run(
                    link,
                    cfg,
                    move |forget| {
                        if forget {
                            disc.forget();
                        }
                        let f = disc.current()?;
                        app3.ui.lock().unwrap().discovered = Some(format!("{} ({}, via {})", f.name, f.addr.ip(), f.via));
                        Some(f.addr)
                    },
                    &mut h,
                    &stop,
                    now_us,
                );
            })
            .expect("net thread");
    }
    // Audio.
    {
        let a = audio.clone();
        std::thread::Builder::new().name("capture".into()).spawn(move || audio::capture_thread(a)).expect("capture thread");
        let a = audio.clone();
        std::thread::Builder::new().name("mic".into()).spawn(move || audio::mic_thread(a, mic_rx)).expect("mic thread");
    }

    ui::run(app.clone());

    // Quit.
    stop.store(true, Ordering::Relaxed);
    audio.stop.store(true, Ordering::Relaxed);
    std::thread::sleep(std::time::Duration::from_millis(300));
    log("Bye");
}

/// Checks GitHub for a newer build; downloads and restarts into it.
/// Returns a message for the user.
pub fn check_update() -> String {
    use std::os::windows::process::CommandExt;
    use std::process::Command;
    const NO_WINDOW: u32 = 0x0800_0000;
    let latest_url = format!("https://github.com/{REPO}/releases/latest");
    let out = Command::new("curl.exe").args(["-sI", &latest_url]).creation_flags(NO_WINDOW).output();
    let Ok(out) = out else { return "Impossible de lancer curl.exe.".into() };
    let head = String::from_utf8_lossy(&out.stdout).to_string();
    let tag = head
        .lines()
        .find(|l| l.to_ascii_lowercase().starts_with("location:"))
        .and_then(|l| l.rsplit('/').next())
        .map(|s| s.trim().to_string());
    let Some(tag) = tag else { return "Impossible de joindre GitHub.".into() };
    let latest: u32 = tag.trim_start_matches(|c: char| !c.is_ascii_digit()).parse().unwrap_or(0);
    if latest == 0 {
        return format!("Version en ligne illisible ({tag}).");
    }
    if latest <= audiorelay_core::BUILD {
        return format!("AudioRelay est à jour (build {}).", audiorelay_core::BUILD);
    }
    let Ok(exe) = std::env::current_exe() else { return "Chemin de l'exe introuvable.".into() };
    let dir = exe.parent().map(|p| p.to_path_buf()).unwrap_or_default();
    let new = dir.join("AudioRelay.new.exe");
    let url = format!("https://github.com/{REPO}/releases/latest/download/AudioRelay.exe");
    let ok = Command::new("curl.exe")
        .args(["-fsSL", "--retry", "3", "-o"])
        .arg(&new)
        .arg(&url)
        .creation_flags(NO_WINDOW)
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !ok {
        let _ = std::fs::remove_file(&new);
        return "Téléchargement de la mise à jour impossible.".into();
    }
    let old = dir.join("AudioRelay.old.exe");
    let _ = std::fs::remove_file(&old);
    if std::fs::rename(&exe, &old).is_err() || std::fs::rename(&new, &exe).is_err() {
        return "Impossible de remplacer l'exe (dossier protégé ?). Remplacez-le à la main.".into();
    }
    let _ = Command::new(&exe).arg("--after-update").spawn();
    String::new()
}
