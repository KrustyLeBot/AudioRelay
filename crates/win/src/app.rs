//! Startup, threads and the glue between network, audio and the tray UI.

use crate::audio;
use crate::devices;
use crate::settings::{self, Settings};
use crate::ui;
use crate::util::{log, now_us, wide};
use audiorelay_core::client::{self, ClientConfig, Handler, Link, Restart, State};
use audiorelay_core::codec::{self, Adaptive, Mode};
use audiorelay_core::discovery::{self, Discovery};
use audiorelay_core::proto::{self, AudioHeader, Stats};
use audiorelay_core::spsc;
use std::net::UdpSocket;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
use windows::Win32::System::Threading::CreateMutexW;

pub const REPO: &str = "KrustyLeBot/AudioRelay";
pub const VB_CABLE_URL: &str = "https://vb-audio.com/Cable/";
pub const VAC_URL: &str = "https://vac.muzychenko.net/en/download.htm";

#[derive(Default)]
pub struct UiState {
    pub state: Option<State>,
    pub stats: Option<Stats>,
    pub stats_at: u64,
    pub discovered: Option<String>,
    /// One row per 5 s, newest last (an hour at most).
    pub history: std::collections::VecDeque<HistoryRow>,
}

/// Five seconds of the link, for the history in the statistics window.
#[derive(Clone, Default)]
pub struct HistoryRow {
    /// Local time, "HH:MM:SS".
    pub time: String,
    /// 0 = no receiver, 1 = receiver, 2 = headset on this PC.
    pub mode: u8,
    /// Latency samples seen (0: connected but no figure).
    pub samples: u32,
    pub latency_avg_us: u32,
    pub latency_max_us: u32,
    pub jitter_buffer_us: u32,
    pub jitter_us: u32,
    pub lost: u32,
    pub late: u32,
    pub cuts: u32,
    pub wifi_dbm: i16,
}

pub const HISTORY_ROW_S: u64 = 5;
const HISTORY_ROWS: usize = 720;

/// Samples the statistics twice a second and files them by 5 s.
fn record_history(app: Arc<App>) {
    use windows::Win32::System::SystemInformation::GetLocalTime;
    let mut row = HistoryRow::default();
    let (mut sum, mut jb_sum, mut n) = (0u64, 0u64, 0u64);
    // Cumulative counters at the previous sample (None: no receiver then).
    let mut prev: Option<(u32, u32, u32)> = None;
    let mut ticks = 0u64;
    while !app.audio.stop.load(Ordering::Relaxed) {
        audio::sleep_unless_stopped(&app.audio, 500);
        ticks += 1;
        let local = app.audio.local_active.load(Ordering::Relaxed);
        let stats = {
            let u = app.ui.lock().unwrap();
            u.stats.clone().filter(|_| now_us().saturating_sub(u.stats_at) < 2_000_000 && u.state.as_ref().is_some_and(|s| s.is_connected()))
        };
        if local {
            let a = app.audio.status.lock().unwrap();
            row.mode = 2;
            if a.local_latency_us > 0 {
                sum += a.local_latency_us as u64;
                n += 1;
                row.latency_max_us = row.latency_max_us.max(a.local_latency_us);
            }
            row.cuts = row.cuts.max(a.local_underruns);
            prev = None;
        } else if let Some(s) = stats {
            row.mode = row.mode.max(1);
            if s.samples > 0 {
                sum += (s.latency_avg_us + s.capture_us) as u64;
                jb_sum += s.jitter_buffer_us as u64;
                n += 1;
                row.latency_max_us = row.latency_max_us.max(s.latency_max_us + s.capture_us);
                row.jitter_us = row.jitter_us.max(s.jitter_us);
            }
            row.wifi_dbm = s.wifi_dbm;
            if let Some((lost, late, cuts)) = prev {
                // A counter that went down means the receiver restarted.
                row.lost += s.packets_lost.saturating_sub(lost);
                row.late += s.packets_late.saturating_sub(late);
                row.cuts += s.alsa_underruns.saturating_sub(cuts);
            }
            prev = Some((s.packets_lost, s.packets_late, s.alsa_underruns));
        } else {
            prev = None;
        }
        if ticks % (HISTORY_ROW_S * 2) != 0 {
            continue;
        }
        let t = unsafe { GetLocalTime() };
        row.time = format!("{:02}:{:02}:{:02}", t.wHour, t.wMinute, t.wSecond);
        row.samples = n as u32;
        if n > 0 {
            row.latency_avg_us = (sum / n) as u32;
            row.jitter_buffer_us = (jb_sum / n) as u32;
        }
        let mut u = app.ui.lock().unwrap();
        if u.history.len() >= HISTORY_ROWS {
            u.history.pop_front();
        }
        u.history.push_back(std::mem::take(&mut row));
        drop(u);
        sum = 0;
        jb_sum = 0;
        n = 0;
    }
}

pub struct App {
    pub ui: Mutex<UiState>,
    pub audio: Arc<audio::Shared>,
    pub link: Arc<Link>,
    /// Receivers seen on the network and the one the user chose.
    pub discovery: Arc<Discovery>,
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
    adaptive: Adaptive,
}

impl Handler for NetHandler {
    fn on_mic(&mut self, h: &AudioHeader, payload: &[u8], arrival: u64) {
        let Some(slot) = self.mic.slot() else { return };
        let mut w = proto::Writer::new(&mut slot.data);
        w.header(proto::Kind::Mic, 0)
            .u32(h.seq)
            .u64(h.capture_ts)
            .u16(h.send_offset_us as u16)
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
        // Compress when the receiver's link is weak (or when asked to).
        let link = &self.app.link;
        let able = s.server_build >= codec::SINCE_BUILD || s.server_build == 0;
        let weak = self.adaptive.update(&s, now_us());
        let on = able
            && match Mode::from_u8(link.compress_mode.load(Ordering::Relaxed)) {
                Mode::Always => true,
                Mode::Never => false,
                Mode::Auto => weak,
            };
        if link.compress.swap(on, Ordering::Relaxed) != on {
            log(&format!("Compression {} (signal {} dBm, jitter {} ms, lost {}, late {})", if on { "on" } else { "off" }, s.wifi_dbm, s.jitter_us / 1000, s.packets_lost, s.packets_late));
        }
        // The headset is on another receiver: go there.
        if let Some(f) = self.app.discovery.leave_for(!s.headset.is_empty()) {
            log(&format!("No headset on this receiver, moving to {} ({})", f.name, f.addr));
            link.reconnect.store(true, Ordering::Relaxed);
        }
        let mut u = self.app.ui.lock().unwrap();
        u.stats = Some(s);
        u.stats_at = now_us();
    }

    fn on_restart(&mut self, r: Restart) {
        log(&format!("Receiver restart: {r:?}"));
        ui::queue_note(
            match r {
                Restart::Accepted => "Le récepteur redémarre, le son revient dans quelques secondes.",
                Restart::Refused => "Ce récepteur (téléphone Android) ne se redémarre pas à distance.",
                Restart::NoAnswer => "Le récepteur n'a pas répondu. Il est peut-être trop ancien : lancez « sudo audiorelay update » dessus.",
                Restart::NotConnected => "Aucun récepteur connecté : impossible de le redémarrer d'ici.",
            }
            .into(),
        );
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
            self.adaptive.reset();
            self.app.link.compress.store(false, Ordering::Relaxed);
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

pub fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--setup-devices") {
        crate::util::init_log("audiorelay-setup");
        unsafe {
            let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
        }
        let n = devices::rename_all();
        log(&format!("Elevated setup renamed {n} endpoints"));
        std::process::exit(0);
    }

    // Single instance (after an update the old one may still be exiting).
    let name = wide("Local\\AudioRelay.SingleInstance");
    let mut tries = if args.iter().any(|a| a == "--after-update") { 300 } else { 1 };
    let _mutex = loop {
        let m = unsafe { CreateMutexW(None, true, PCWSTR(name.as_ptr())) };
        let exists = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
        if !exists {
            break m;
        }
        tries -= 1;
        if tries <= 0 {
            // Launched by hand although it already runs (its icon is easy
            // to miss): show the window of the running one.
            if !ui::show_running_instance() {
                ui::message_box("AudioRelay est déjà lancé mais ne répond pas. Redémarrez le PC.", true);
            }
            return;
        }
        // Close our handle, or the mutex would stay alive because of us.
        if let Ok(h) = m {
            unsafe {
                let _ = windows::Win32::Foundation::CloseHandle(h);
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    };
    // Only now: a second launch must not rotate the logs of the running one.
    crate::util::init_log("audiorelay");
    std::panic::set_hook(Box::new(|i| log(&format!("PANIC: {i}"))));
    log(&format!("AudioRelay {} starting, args {:?}", audiorelay_core::version_string(), &args[1..]));
    // 1 ms timer resolution: the audio loops poll every millisecond.
    // Windows 11 ignores it (and may slow the process down with EcoQoS)
    // for a process with no visible window, like this tray app: opt out.
    unsafe {
        windows::Win32::Media::timeBeginPeriod(1);
        use windows::Win32::System::Threading::*;
        let state = PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED | PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
            StateMask: 0,
        };
        let r = SetProcessInformation(
            GetCurrentProcess(),
            ProcessPowerThrottling,
            &state as *const _ as *const core::ffi::c_void,
            std::mem::size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        );
        log(&format!("Power throttling opt-out: {}", if r.is_ok() { "ok" } else { "refused" }));
    }

    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }

    let first_run = !Settings::exists();
    let mut settings = Settings::load();
    if first_run {
        settings::set_autostart(true);
    }
    if settings::repair_autostart(&mut settings.cfg) {
        ui::queue_note("Démarrage automatique réparé : AudioRelay se lancera avec Windows.".into());
    }
    settings.save();

    let sock = match UdpSocket::bind(("0.0.0.0", 0)) {
        Ok(s) => s,
        Err(e) => {
            ui::message_box(&format!("AudioRelay ne peut pas ouvrir de connexion réseau : {e}"), true);
            return;
        }
    };
    let link = Link::new(sock.try_clone().expect("socket clone"), settings.key());
    link.compress_mode.store(Mode::from_config(settings.cfg.get("compression")) as u8, Ordering::Relaxed);
    let stop = Arc::new(AtomicBool::new(false));
    let audio = Arc::new(audio::Shared {
        link: link.clone(),
        stop: AtomicBool::new(false),
        status: Mutex::new(audio::AudioStatus::default()),
        mic_rate: AtomicU32::new(proto::SAMPLE_RATE),
        local_enabled: AtomicBool::new(settings.local_mode()),
        local_active: AtomicBool::new(false),
        local_filter: Mutex::new(settings.local_device()),
        cable_capture: AtomicBool::new(settings.cfg.get_bool("cable_capture", false)),
        low_latency_cables: AtomicBool::new(settings.cfg.get_bool("low_latency_cables", true)),
        device_gen: AtomicU32::new(0),
        suspended: AtomicBool::new(false),
        woke_at: AtomicU64::new(0),
    });
    let manual = settings.cfg.get("server").and_then(discovery::parse_manual);
    let discovery = Arc::new(Discovery::start());
    discovery.set_preferred(settings.cfg.get("receiver").map(|s| s.to_string()));
    let client_id = settings.client_id();
    let app = Arc::new(App {
        ui: Mutex::new(UiState::default()),
        audio: audio.clone(),
        link: link.clone(),
        discovery: discovery.clone(),
        settings: Mutex::new(settings),
        stop: stop.clone(),
        first_run,
    });

    let (mic_tx, mic_rx) = spsc::channel(128);
    // Local mode: capture → headset on this PC, headset mic → mic thread.
    let (local_tx, local_rx) = spsc::channel(256);
    let (local_mic_tx, local_mic_rx) = spsc::channel(256);

    // Network.
    {
        let app2 = app.clone();
        let link = link.clone();
        let stop = stop.clone();
        std::thread::Builder::new()
            .name("net".into())
            .spawn(move || {
                let disc = discovery;
                let host = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "PC".into());
                let cfg = ClientConfig { client_id, name: host, manual };
                let mut h = NetHandler { app: app2.clone(), mic: mic_tx, adaptive: Adaptive::default() };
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
        std::thread::Builder::new().name("capture".into()).spawn(move || audio::capture_thread(a, local_tx)).expect("capture thread");
        let a = audio.clone();
        std::thread::Builder::new().name("mic".into()).spawn(move || audio::mic_thread(a, mic_rx, local_mic_rx)).expect("mic thread");
        let a = audio.clone();
        std::thread::Builder::new()
            .name("local".into())
            .spawn(move || crate::local::local_thread(a, local_rx, local_mic_tx))
            .expect("local thread");
    }

    {
        let a = app.clone();
        std::thread::Builder::new().name("history".into()).spawn(move || record_history(a)).expect("history thread");
    }
    // A line of figures in the log now and then: enough to tell, after the
    // fact, where the sound stopped (captured, handed over, played).
    {
        let a = audio.clone();
        std::thread::Builder::new().name("diag".into()).spawn(move || log_figures(a)).expect("diag thread");
    }

    // Windows defaults: checked at start and whenever the device list
    // changes (a new headset, a driver install such as Voicemeeter...).
    {
        let a = audio.clone();
        std::thread::Builder::new().name("defaults".into()).spawn(move || watch_defaults(a)).expect("defaults thread");
    }

    ui::run(app.clone());

    // Quit.
    stop.store(true, Ordering::Relaxed);
    audio.stop.store(true, Ordering::Relaxed);
    std::thread::sleep(std::time::Duration::from_millis(300));
    log("Bye");
}

/// Runs this exe elevated with `--setup-devices` (renames the VAC lines;
/// Windows asks for administrator rights). Returns true on success.
pub fn run_elevated_setup() -> bool {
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

/// Logs the audio figures every 10 s for the first two minutes (after the
/// start and after each wake-up), then every 5 minutes.
fn log_figures(a: Arc<audio::Shared>) {
    let pct = |v: u16| v as u32 * 100 / 32767;
    let mut n = 0u32;
    let mut woke = 0u64;
    while !a.stop.load(Ordering::Relaxed) {
        audio::sleep_unless_stopped(&a, 10_000);
        let w = a.woke_at.load(Ordering::Relaxed);
        if w != woke {
            woke = w;
            n = 0;
        }
        n += 1;
        if n > 12 && n % 30 != 0 {
            continue;
        }
        let s = a.status.lock().unwrap().clone();
        log(&format!(
            "Figures: local {} | captured L {} % R {} % chat {} % | to receiver {} packets | local: {} packets, played L {} % R {} % chat {} %, {} gaps, {} µs | wake capture {:?} local {:?} µs{}{}{}",
            if a.local_active.load(Ordering::Relaxed) { "on" } else { "off" },
            pct(s.capture_peak.0),
            pct(s.capture_peak.1),
            pct(s.capture_peak.2),
            s.packets_sent,
            s.local_packets,
            pct(s.local_peak.0),
            pct(s.local_peak.1),
            pct(s.local_peak.2),
            s.local_underruns,
            s.local_latency_us,
            s.capture_wake_us,
            s.local_wake_us,
            s.capture_error.map(|e| format!(" | capture error: {e}")).unwrap_or_default(),
            s.local_error.map(|e| format!(" | local error: {e}")).unwrap_or_default(),
            s.mic_error.map(|e| format!(" | mic error: {e}")).unwrap_or_default(),
        ));
    }
}

fn watch_defaults(a: Arc<audio::Shared>) {
    unsafe {
        let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
    }
    // Let the first-run setup go first.
    std::thread::sleep(std::time::Duration::from_secs(3));
    let mut last: Option<Vec<String>> = None;
    let mut last_cables: Option<Vec<String>> = None;
    while !a.stop.load(Ordering::Relaxed) {
        if a.suspended.load(Ordering::Relaxed) {
            // Windows may move its defaults while the devices come back:
            // check them again after the wake-up.
            last = None;
            audio::sleep_unless_stopped(&a, 500);
            continue;
        }
        let eps = devices::list();
        let mut ids: Vec<String> = eps.iter().map(|e| e.id.clone()).collect();
        ids.sort();
        // Only the cables matter to the audio threads: a headset that comes
        // and goes (local mode) must not restart the capture.
        let mut cables: Vec<String> =
            eps.iter().filter(|e| devices::vac_line(e).is_some() || devices::classify(e).is_some()).map(|e| e.id.clone()).collect();
        cables.sort();
        if last_cables.as_ref() != Some(&cables) {
            if last_cables.is_some() {
                log("Cable list changed; reconfiguring");
                a.device_gen.fetch_add(1, Ordering::Relaxed);
            }
            last_cables = Some(cables);
        }
        if last.as_ref() != Some(&ids) {
            // Any device change (headset plugged in...) may move the
            // Windows defaults: check them.
            last = Some(ids);
            if devices::missing().game {
                std::thread::sleep(std::time::Duration::from_secs(2));
                continue;
            }
            // Local mode off with the headset on this PC: the user may
            // want Windows to play on it directly.
            let filter = a.local_filter.lock().unwrap().clone();
            let leave = !a.local_enabled.load(Ordering::Relaxed) && devices::find_local(&filter).is_some();
            let wrong = devices::wrong_defaults();
            if !wrong.is_empty() && !leave {
                log(&format!("Windows defaults not on AudioRelay: {wrong:?}; fixing"));
                let ok = devices::set_windows_defaults();
                ui::queue_note(if ok {
                    format!("Windows avait changé : {}. Remis sur AudioRelay.", wrong.join(", "))
                } else {
                    format!("Windows a changé : {}. Bouton « Reconfigurer ».", wrong.join(", "))
                });
            }
        }
        std::thread::sleep(std::time::Duration::from_secs(2));
    }
}

/// Checks GitHub for a newer build; downloads and restarts into it.
/// Returns a message for the user.
/// `reopen`: position of the statistics window to open again ("x,y,w,h").
pub fn check_update(reopen: Option<String>) -> String {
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
    let mut cmd = Command::new(&exe);
    cmd.arg("--after-update");
    if let Some(r) = reopen {
        cmd.arg("--show-stats").arg(r);
    }
    let _ = cmd.spawn();
    String::new()
}
