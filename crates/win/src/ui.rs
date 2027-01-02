//! Notification-area icon, menu, statistics window and password prompt
//! (plain Win32, no framework).

use crate::app::{self, App};
use crate::audio::AudioStatus;
use crate::devices;
use crate::settings;
use crate::util::{fill_wide, log, now_us, wide};
use audiorelay_core::client::State;
use audiorelay_core::proto::{self, Stats};
use std::cell::RefCell;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

const WM_TRAY: u32 = WM_APP + 1;
const WM_UPDATE_DONE: u32 = WM_APP + 2;
const WM_SHOW_STATS: u32 = WM_APP + 3;
const TIMER_ID: usize = 1;
/// Timer ticks (500 ms) between the wake-up and the audio devices: the USB
/// headset needs a moment to come back.
const WAKE_TICKS: u32 = 6;
/// Same, when Windows never announced the wake-up: the timer only runs
/// while the PC is awake, so this much running time means it is.
const WAKE_TICKS_UNTOLD: u32 = 20;

const ID_STATS: usize = 10;
const ID_PAUSE: usize = 11;
const ID_AUTOSTART: usize = 12;
const ID_PASSWORD: usize = 13;
const ID_UPDATE: usize = 14;
const ID_RENAME: usize = 15;
const ID_LOG: usize = 16;
const ID_SETUP_HELP: usize = 17;
const ID_LOCAL: usize = 18;
const ID_QUIT: usize = 19;
const ID_RESTART: usize = 20;
/// Receiver choice: ID_RECEIVER_ANY, then one id per receiver seen.
const ID_RECEIVER_ANY: usize = 200;
const ID_RECEIVER_FIRST: usize = 201;
const ID_RECEIVER_LAST: usize = 232;
/// Compression choice: automatic, always, never (`codec::Mode` order).
const ID_COMPRESS_FIRST: usize = 240;
const ID_COMPRESS_LAST: usize = 242;

#[derive(Clone, Copy, PartialEq, Eq)]
enum IconColor {
    Green,
    Orange,
    Red,
    Grey,
}

struct Ctx {
    app: Arc<App>,
    hwnd: HWND,
    nid: NOTIFYICONDATAW,
    icons: [HICON; 4],
    current_icon: IconColor,
    taskbar_created: u32,
    status_hwnd: HWND,
    status_edit: HWND,
    status_text: String,
    font: HFONT,
    last_state: Option<State>,
    password_prompted_for: Option<State>,
    welcome_shown: bool,
    missing_shown: bool,
    rename_tried: bool,
    /// Receiver names behind the ids of the last menu shown.
    menu_receivers: Vec<String>,
    update_msg: Option<String>,
    /// Timer ticks left before the audio devices reopen after a sleep.
    wake_in: u32,
}

thread_local! {
    static CTX: RefCell<Option<Ctx>> = const { RefCell::new(None) };
    static PW_RESULT: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// Runs `f` with the UI context. Window procedures can be re-entered (a
/// `ShowWindow` sends `WM_SIZE` synchronously), so a busy context is skipped
/// instead of panicking.
fn with_ctx<R>(f: impl FnOnce(&mut Ctx) -> R) -> Option<R> {
    CTX.with(|c| match c.try_borrow_mut() {
        Ok(mut g) => g.as_mut().map(f),
        Err(_) => None,
    })
}

/// Edit control of the statistics window (read by its window procedure
/// without touching the context).
static STATUS_EDIT: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

pub fn message_box(text: &str, error: bool) {
    let t = wide(text);
    let flags = if error { MB_ICONERROR } else { MB_ICONINFORMATION };
    unsafe {
        MessageBoxW(None, PCWSTR(t.as_ptr()), w!("AudioRelay"), flags | MB_OK | MB_SETFOREGROUND);
    }
}

fn ask_yes_no(text: &str) -> bool {
    let t = wide(text);
    unsafe { MessageBoxW(None, PCWSTR(t.as_ptr()), w!("AudioRelay"), MB_ICONQUESTION | MB_YESNO | MB_SETFOREGROUND) == IDYES }
}

fn open_url(url: &str) {
    let u = wide(url);
    unsafe {
        ShellExecuteW(None, w!("open"), PCWSTR(u.as_ptr()), PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL);
    }
}

/// 32-bit ARGB round icon drawn in memory.
fn make_icon(color: IconColor) -> HICON {
    let size = unsafe { GetSystemMetrics(SM_CXSMICON) }.clamp(16, 64);
    let (r, g, b) = match color {
        IconColor::Green => (0x2e, 0xb8, 0x5c),
        IconColor::Orange => (0xf0, 0x9a, 0x1a),
        IconColor::Red => (0xd9, 0x3a, 0x3a),
        IconColor::Grey => (0x88, 0x88, 0x88),
    };
    unsafe {
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: size,
                biHeight: -size,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        let Ok(color_bmp) = CreateDIBSection(None, &bmi, DIB_RGB_COLORS, &mut bits, None, 0) else {
            return LoadIconW(None, IDI_APPLICATION).unwrap_or_default();
        };
        let px = std::slice::from_raw_parts_mut(bits as *mut u32, (size * size) as usize);
        let c = size as f32 / 2.0;
        let rad = c - 0.5;
        for y in 0..size {
            for x in 0..size {
                let dx = x as f32 + 0.5 - c;
                let dy = y as f32 + 0.5 - c;
                let d = (dx * dx + dy * dy).sqrt();
                // Anti-aliased disc with a lighter "headset" arc inside.
                let a = (rad - d + 0.5).clamp(0.0, 1.0);
                let ring = d > rad * 0.42 && d < rad * 0.62 && dy < rad * 0.25;
                let (rr, gg, bb) = if ring { (255, 255, 255) } else { (r, g, b) };
                let alpha = (a * 255.0) as u32;
                let pm = |v: u32| v * alpha / 255;
                px[(y * size + x) as usize] = (alpha << 24) | (pm(rr) << 16) | (pm(gg) << 8) | pm(bb);
            }
        }
        let mask = CreateBitmap(size, size, 1, 1, None);
        let info = ICONINFO { fIcon: TRUE, xHotspot: 0, yHotspot: 0, hbmMask: mask, hbmColor: color_bmp };
        let icon = CreateIconIndirect(&info).unwrap_or_default();
        let _ = DeleteObject(color_bmp.into());
        let _ = DeleteObject(mask.into());
        icon
    }
}

fn state_color(app: &App, state: &Option<State>) -> IconColor {
    if app.audio.local_active.load(Ordering::Relaxed) {
        return IconColor::Green;
    }
    if app.link.paused.load(Ordering::Relaxed) {
        return IconColor::Grey;
    }
    match state {
        Some(State::Connected { .. }) => {
            let a = app.audio.status.lock().unwrap();
            if a.capture_error.is_some() {
                IconColor::Orange
            } else {
                IconColor::Green
            }
        }
        Some(State::Searching) | Some(State::Connecting(_)) | None => IconColor::Orange,
        _ => IconColor::Red,
    }
}

fn ms(us: u32) -> String {
    format!("{:.1} ms", us as f64 / 1000.0)
}

fn link_label(s: &Stats) -> String {
    match s.link {
        proto::LINK_ETHERNET => "Ethernet".into(),
        proto::LINK_WIFI => {
            if s.wifi_quality == 255 {
                "Wi-Fi".into()
            } else {
                format!("Wi-Fi, signal {} dBm (qualité {} %)", s.wifi_dbm, s.wifi_quality)
            }
        }
        _ => "inconnu".into(),
    }
}

fn status_text(app: &App) -> String {
    let u = app.ui.lock().unwrap();
    let a: AudioStatus = app.audio.status.lock().unwrap().clone();
    let mut t = String::new();
    let state = u.state.clone().unwrap_or(State::Searching);
    t += &format!("AudioRelay {}   (rafraîchi toutes les 0,5 s)\r\n\r\n", audiorelay_core::version_string());
    if app.audio.local_active.load(Ordering::Relaxed) {
        t += &format!("MODE LOCAL        : casque branché sur ce PC ({})\r\n", a.local_headset);
        t += "                    rien ne passe par le réseau\r\n";
        if a.local_latency_us > 0 {
            t += &format!("  Latence locale  : {}  (Windows → casque, capture comprise)\r\n", ms(a.local_latency_us));
        }
        t += &format!("  Coupures        : {}\r\n", a.local_underruns);
        t += &format!("  Niveaux joués   : gauche {}   droite {}   chat {}\r\n", pct(a.local_peak.0), pct(a.local_peak.1), pct(a.local_peak.2));
        if a.local_wake_us.1 > 0 {
            t += &format!("  Réveil boucle   : {} en moyenne, {} au pire  (doit rester près de 1 ms)\r\n", ms(a.local_wake_us.0), ms(a.local_wake_us.1));
        }
        t += "\r\n";
    } else if !app.audio.local_enabled.load(Ordering::Relaxed) {
        t += "Mode local        : désactivé (menu)\r\n";
    }
    if let Some(e) = &a.local_error {
        t += &format!("  ⚠ {e}\r\n");
    }
    t += &format!("Connexion         : {}\r\n", state.label());
    if let Some(d) = &u.discovered {
        t += &format!("Récepteur trouvé  : {d}\r\n");
    }
    if app.link.paused.load(Ordering::Relaxed) {
        t += "                    EN PAUSE (rien n'est envoyé)\r\n";
    }
    t += "\r\n";
    let fresh = u.stats.as_ref().filter(|_| now_us().saturating_sub(u.stats_at) < 2_000_000);
    match fresh {
        Some(s) if s.samples > 0 => {
            let cap = s.capture_us;
            t += "LATENCE PC → récepteur prêt à jouer (fenêtre de 0,5 s)\r\n";
            t += &format!(
                "  Totale          : moyenne {}   min {}   max {}   99e centile {}\r\n",
                ms(s.latency_avg_us + cap),
                ms(s.latency_min_us + cap),
                ms(s.latency_max_us + cap),
                ms(s.latency_p99_us + cap)
            );
            t += &format!("  Capture Windows : {}  (du mixeur Windows à AudioRelay)\r\n", ms(cap));
            // Receivers before build 29 read the packet header differently:
            // their total is right, their breakdown is not.
            if s.server_build >= 29 {
                t += &format!("  Mise en paquet  : {}\r\n", ms(s.packetize_us));
                t += &format!("  Réseau (aller)  : {}\r\n", ms(s.network_us));
                t += &format!("  Tampon de gigue : {}  (marge actuelle {})\r\n", ms(s.jitter_buffer_us), ms(s.target_margin_us));
            } else {
                t += &format!("  Détail          : indisponible, récepteur trop ancien (build {}). Mets-le à jour.\r\n", s.server_build);
            }
            t += &format!("  Sortie audio    : {}  (ALSA sur le Pi, AAudio/USB sur Android)\r\n", ms(s.alsa_buffer_us));
            t += "\r\n";
            if s.server_build >= 29 {
                t += &format!("Gigue réseau      : {}\r\n", ms(s.jitter_us));
            }
            let mode = app.link.compress_mode.load(Ordering::Relaxed);
            let why = ["automatique", "toujours", "jamais"][(mode as usize).min(2)];
            if app.link.compress.load(Ordering::Relaxed) {
                t += &format!("Compression       : oui ({why}), 1 paquet par 10 ms, environ +10 ms\r\n");
            } else if s.server_build != 0 && s.server_build < audiorelay_core::codec::SINCE_BUILD {
                t += &format!("Compression       : impossible, récepteur trop ancien (build {}). Mets-le à jour.\r\n", s.server_build);
            } else {
                t += &format!("Compression       : non ({why})\r\n");
            }
        }
        Some(_) => t += "Latence           : en attente d'audio et de synchronisation d'horloge…\r\n\r\n",
        None => t += "Latence           : pas de statistiques du récepteur\r\n\r\n",
    }
    if let Some(s) = fresh {
        t += &format!("Paquets           : reçus {}   perdus {}   en retard {}\r\n", s.packets_received, s.packets_lost, s.packets_late);
        t += &format!("Coupures sortie   : {}   (débordements micro : {})\r\n", s.alsa_underruns, s.mic_overruns);
        t += &format!("CPU du récepteur  : {:.1} %\r\n", s.cpu_permille as f64 / 10.0);
        t += &format!("Réseau récepteur  : {}\r\n", link_label(s));
        t += &format!(
            "Casque            : {}\r\n",
            if s.headset.is_empty() { "aucun casque branché sur le récepteur".to_string() } else { format!("{} ({})", s.headset, s.route) }
        );
        t += &format!("PC connectés      : {}\r\n", s.clients);
        t += &format!("Version récepteur : build {}\r\n", s.server_build);
    }
    t += "\r\nPÉRIPHÉRIQUES WINDOWS\r\n";
    t += &format!("  Game  : {}\r\n", if a.game.is_empty() { "—" } else { &a.game });
    t += &format!("  Chat  : {}\r\n", if a.chat.is_empty() { "—" } else { &a.chat });
    t += &format!("  Micro : {}  (tampon {})\r\n", if a.mic.is_empty() { "—" } else { &a.mic }, ms(a.mic_fill_us));
    if a.mic_latency_us > 0 {
        t += &format!("  Latence micro : {}  (casque → micro virtuel Windows, sans Discord)\r\n", ms(a.mic_latency_us));
        t += &format!("  Coupures micro : {}\r\n", a.mic_underruns);
    }
    if a.capture_chunk_us > 0 {
        t += &format!("  Blocs de capture : {}  (Windows les donne d'avance : aucun retard)\r\n", ms(a.capture_chunk_us));
    }
    if a.capture_wake_us.1 > 0 {
        t += &format!("  Réveil capture : {} en moyenne, {} au pire  (doit rester près de 1 ms)\r\n", ms(a.capture_wake_us.0), ms(a.capture_wake_us.1));
    }
    t += &format!("  Niveaux captés : gauche {}   droite {}   chat {}\r\n", pct(a.capture_peak.0), pct(a.capture_peak.1), pct(a.capture_peak.2));
    if !a.cables.is_empty() {
        t += &format!("  Câbles : {}\r\n", a.cables);
    }
    if !a.capture_path.is_empty() {
        t += &format!("  Capture : {}\r\n", a.capture_path);
    }
    t += &format!(
        "  Mixeur Windows : période {}{}\r\n",
        ms(a.engine_period_us),
        if a.low_latency { " (mode faible latence actif)" } else { "" }
    );
    if let Some(e) = &a.capture_error {
        t += &format!("  ⚠ {e}\r\n");
    }
    if let Some(e) = &a.mic_error {
        t += &format!("  ⚠ {e}\r\n");
    }
    t += &format!("  Paquets envoyés : {}\r\n", a.packets_sent);
    t += &history_text(&u.history);
    t
}

/// The last minutes, one line per 5 s, newest first, with a bar for the
/// worst latency (one block per 10 ms).
fn history_text(h: &std::collections::VecDeque<crate::app::HistoryRow>) -> String {
    let mut t = String::from("\r\nHISTORIQUE (une ligne par 5 s, la plus récente en haut)\r\n");
    if h.is_empty() {
        t += "  (rien encore)\r\n";
        return t;
    }
    let with: Vec<&crate::app::HistoryRow> = h.iter().filter(|r| r.samples > 0).collect();
    let minutes = h.len() as u64 * crate::app::HISTORY_ROW_S / 60;
    if !with.is_empty() {
        let avg = with.iter().map(|r| r.latency_avg_us as u64).sum::<u64>() / with.len() as u64;
        let max = with.iter().map(|r| r.latency_max_us).max().unwrap_or(0);
        t += &format!(
            "  Sur {} min : latence moyenne {}, pire {} ; paquets perdus {}, en retard {} ; coupures {} ; sans récepteur {} s\r\n",
            minutes.max(1),
            ms(avg as u32),
            ms(max),
            h.iter().filter(|r| r.mode == 1).map(|r| r.lost as u64).sum::<u64>(),
            h.iter().filter(|r| r.mode == 1).map(|r| r.late as u64).sum::<u64>(),
            h.iter().filter(|r| r.mode == 1).map(|r| r.cuts as u64).sum::<u64>(),
            h.iter().filter(|r| r.mode == 0).count() as u64 * crate::app::HISTORY_ROW_S,
        );
    }
    t += "  heure     moyenne    pire      tampon   gigue   perdus retard coupures signal\r\n";
    for r in h.iter().rev().take(240) {
        match r.mode {
            0 => t += &format!("  {}  pas de récepteur\r\n", r.time),
            _ if r.samples == 0 => t += &format!("  {}  {}\r\n", r.time, if r.mode == 2 { "casque sur ce PC" } else { "connecté, pas de son mesuré" }),
            2 => t += &format!("  {}  {:>8}  {:>8}  casque sur ce PC  {}\r\n", r.time, ms(r.latency_avg_us), ms(r.latency_max_us), bar(r.latency_max_us)),
            _ => {
                t += &format!(
                    "  {}  {:>8}  {:>8}  {:>8} {:>8}  {:>5} {:>6} {:>8} {:>4}  {}\r\n",
                    r.time,
                    ms(r.latency_avg_us),
                    ms(r.latency_max_us),
                    ms(r.jitter_buffer_us),
                    ms(r.jitter_us),
                    r.lost,
                    r.late,
                    r.cuts,
                    r.wifi_dbm,
                    bar(r.latency_max_us)
                )
            }
        }
    }
    t
}

fn bar(us: u32) -> String {
    let n = ((us + 5_000) / 10_000).min(30) as usize;
    let mut s = "█".repeat(n);
    if us > 305_000 {
        s.push('+');
    }
    s
}

/// Peak level as a percentage of full scale.
fn pct(v: u16) -> String {
    format!("{:.0} %", v as f64 * 100.0 / 32767.0)
}

fn tooltip(app: &App) -> String {
    let u = app.ui.lock().unwrap();
    let state = u.state.clone().unwrap_or(State::Searching);
    drop(u);
    if app.audio.local_active.load(Ordering::Relaxed) {
        let l = app.audio.status.lock().unwrap().local_latency_us;
        return if l > 0 { format!("AudioRelay : casque sur ce PC, {:.0} ms", l as f64 / 1000.0) } else { "AudioRelay : casque sur ce PC".into() };
    }
    if app.link.paused.load(Ordering::Relaxed) {
        return "AudioRelay : en pause".into();
    }
    match (&state, app.latency_ms()) {
        (State::Connected { .. }, Some(l)) => format!("AudioRelay : {l:.0} ms"),
        (State::Connected { .. }, None) => "AudioRelay : connecté".into(),
        _ => format!("AudioRelay : {}", state.label()),
    }
}

fn notify(ctx: &mut Ctx, title: &str, text: &str) {
    ctx.nid.uFlags = NIF_INFO;
    fill_wide(&mut ctx.nid.szInfoTitle, title);
    fill_wide(&mut ctx.nid.szInfo, text);
    ctx.nid.dwInfoFlags = NIIF_INFO;
    unsafe {
        let _ = Shell_NotifyIconW(NIM_MODIFY, &ctx.nid);
    }
    ctx.nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
}

static NOTE: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// Shows `text` as a tray notification at the next refresh (any thread).
pub fn queue_note(text: String) {
    *NOTE.lock().unwrap() = Some(text);
}

fn refresh(ctx: &mut Ctx) {
    if let Some(n) = NOTE.lock().unwrap().take() {
        notify(ctx, "AudioRelay", &n);
    }
    let app = ctx.app.clone();
    let state = app.ui.lock().unwrap().state.clone();
    let color = state_color(&app, &state);
    let tip = tooltip(&app);
    fill_wide(&mut ctx.nid.szTip, &tip);
    ctx.nid.uFlags = NIF_TIP | NIF_ICON | NIF_MESSAGE;
    if color != ctx.current_icon {
        ctx.current_icon = color;
        ctx.nid.hIcon = ctx.icons[color as usize];
    }
    unsafe {
        // At logon the taskbar may not be ready for the first try: as long
        // as the icon is not there, add it again.
        if !Shell_NotifyIconW(NIM_MODIFY, &ctx.nid).as_bool() && Shell_NotifyIconW(NIM_ADD, &ctx.nid).as_bool() {
            log("Tray icon added (it was missing)");
        }
    }
    if !ctx.status_hwnd.is_invalid() && unsafe { IsWindowVisible(ctx.status_hwnd) }.as_bool() {
        let text = status_text(&app);
        if text != ctx.status_text {
            let w = wide(&text);
            unsafe {
                // Keep the scroll position (the history is below the fold):
                // EM_GETFIRSTVISIBLELINE, then EM_LINESCROLL after the update.
                let first = SendMessageW(ctx.status_edit, 0x00CE, None, None).0;
                let _ = SendMessageW(ctx.status_edit, WM_SETREDRAW, Some(WPARAM(0)), None);
                let _ = SetWindowTextW(ctx.status_edit, PCWSTR(w.as_ptr()));
                if first > 0 {
                    let _ = SendMessageW(ctx.status_edit, 0x00B6, Some(WPARAM(0)), Some(LPARAM(first)));
                }
                let _ = SendMessageW(ctx.status_edit, WM_SETREDRAW, Some(WPARAM(1)), None);
                let _ = windows::Win32::Graphics::Gdi::InvalidateRect(Some(ctx.status_edit), None, true);
            }
            ctx.status_text = text;
        }
    }
    // State transitions worth a notification.
    if state != ctx.last_state {
        if let Some(s) = &state {
            match s {
                State::Connected { server_name, .. } => {
                    if !matches!(ctx.last_state, Some(State::Connected { .. })) {
                        notify(ctx, "AudioRelay", &format!("Connecté à {server_name}."));
                    }
                }
                State::VersionMismatch(..) | State::PiRefusedNoPassword | State::TooManyClients => notify(ctx, "AudioRelay", &s.label()),
                _ => {}
            }
        }
        ctx.last_state = state.clone();
    }
}

fn show_status() {
    let Some(h) = with_ctx(|c| {
        c.status_text.clear();
        c.status_hwnd
    }) else {
        return;
    };
    unsafe {
        let _ = ShowWindow(h, SW_SHOWNORMAL);
        let _ = SetForegroundWindow(h);
    }
    with_ctx(refresh);
}

fn show_menu(hwnd: HWND) {
    let Some((app, state_label, lat, headset)) = with_ctx(|c| {
        let u = c.app.ui.lock().unwrap();
        let st = u.state.clone().unwrap_or(State::Searching).label();
        let hs = u.stats.as_ref().map(|s| if s.headset.is_empty() { "Casque : aucun".to_string() } else { format!("Casque : {}", s.headset) });
        drop(u);
        if c.app.audio.local_active.load(Ordering::Relaxed) {
            let l = c.app.audio.status.lock().unwrap().local_latency_us;
            let lat = (l > 0).then(|| l as f64 / 1000.0);
            return (c.app.clone(), "Mode local : casque sur ce PC".to_string(), lat, None);
        }
        (c.app.clone(), st, c.app.latency_ms(), hs)
    }) else {
        return;
    };
    unsafe {
        let Ok(m) = CreatePopupMenu() else { return };
        let add = |flags: MENU_ITEM_FLAGS, id: usize, text: &str| {
            let t = wide(text);
            let _ = AppendMenuW(m, flags, id, PCWSTR(t.as_ptr()));
        };
        add(MF_STRING | MF_GRAYED, 0, &state_label);
        if let Some(l) = lat {
            add(MF_STRING | MF_GRAYED, 0, &format!("Latence : {l:.1} ms"));
        }
        if let Some(h) = headset {
            add(MF_STRING | MF_GRAYED, 0, &h);
        }
        let _ = AppendMenuW(m, MF_SEPARATOR, 0, PCWSTR::null());
        add(MF_STRING, ID_STATS, "Statistiques…");
        let paused = app.link.paused.load(Ordering::Relaxed);
        add(MF_STRING | if paused { MF_CHECKED } else { MF_UNCHECKED }, ID_PAUSE, "Pause");
        let local = app.audio.local_enabled.load(Ordering::Relaxed);
        add(MF_STRING | if local { MF_CHECKED } else { MF_UNCHECKED }, ID_LOCAL, "Mode local (casque branché sur ce PC)");
        let auto = settings::autostart_enabled();
        add(MF_STRING | if auto { MF_CHECKED } else { MF_UNCHECKED }, ID_AUTOSTART, "Démarrage automatique");
        add(MF_STRING, ID_PASSWORD, "Mot de passe du récepteur…");
        // Which receiver, when several are on the network (Pi, phone...).
        if let Ok(sub) = CreatePopupMenu() {
            let chosen = app.discovery.preferred();
            let seen = app.discovery.all();
            let sub_add = |flags: MENU_ITEM_FLAGS, id: usize, text: &str| {
                let t = wide(text);
                let _ = AppendMenuW(sub, flags, id, PCWSTR(t.as_ptr()));
            };
            sub_add(MF_STRING | if chosen.is_none() { MF_CHECKED } else { MF_UNCHECKED }, ID_RECEIVER_ANY, "Automatique (celui qui a le casque)");
            let mut listed = false;
            for (i, f) in seen.iter().take(ID_RECEIVER_LAST - ID_RECEIVER_FIRST + 1).enumerate() {
                let on = chosen.as_ref().is_some_and(|c| c.eq_ignore_ascii_case(&f.name));
                listed |= on;
                sub_add(MF_STRING | if on { MF_CHECKED } else { MF_UNCHECKED }, ID_RECEIVER_FIRST + i, &format!("{} ({}){}", f.name, f.addr.ip(), if f.headset == Some(true) { ", casque branché" } else { "" }));
            }
            if let (Some(c), false) = (&chosen, listed) {
                sub_add(MF_STRING | MF_CHECKED | MF_GRAYED, 0, &format!("{c} (introuvable pour l'instant)"));
            }
            let t = wide(&format!("Récepteur ({} trouvé{})", seen.len(), if seen.len() > 1 { "s" } else { "" }));
            let _ = AppendMenuW(m, MF_POPUP, sub.0 as usize, PCWSTR(t.as_ptr()));
            with_ctx(|c| c.menu_receivers = seen.iter().map(|f| f.name.clone()).collect());
        }
        let connected = app.ui.lock().unwrap().state.as_ref().is_some_and(|s| s.is_connected());
        add(MF_STRING | if connected { MF_ENABLED } else { MF_GRAYED }, ID_RESTART, "Redémarrer le récepteur");
        if let Ok(sub) = CreatePopupMenu() {
            let mode = app.link.compress_mode.load(Ordering::Relaxed) as usize;
            for (i, text) in ["Automatique (quand le Wi-Fi du récepteur est faible)", "Toujours", "Jamais"].iter().enumerate() {
                let t = wide(text);
                let _ = AppendMenuW(sub, MF_STRING | if i == mode { MF_CHECKED } else { MF_UNCHECKED }, ID_COMPRESS_FIRST + i, PCWSTR(t.as_ptr()));
            }
            let t = wide("Compression du son");
            let _ = AppendMenuW(m, MF_POPUP, sub.0 as usize, PCWSTR(t.as_ptr()));
        }
        let _ = AppendMenuW(m, MF_SEPARATOR, 0, PCWSTR::null());
        add(MF_STRING, ID_SETUP_HELP, "Aide : réglages Windows et Discord");
        add(MF_STRING, ID_RENAME, "Reconfigurer (câbles et Windows)");
        add(MF_STRING, ID_UPDATE, "Rechercher une mise à jour");
        add(MF_STRING, ID_LOG, "Ouvrir le journal");
        let _ = AppendMenuW(m, MF_SEPARATOR, 0, PCWSTR::null());
        add(MF_STRING, ID_QUIT, "Quitter");
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(hwnd);
        let _ = TrackPopupMenu(m, TPM_RIGHTBUTTON | TPM_BOTTOMALIGN, pt.x, pt.y, Some(0), hwnd, None);
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(m);
    }
}

/// The setup table, with the device names as this PC shows them.
fn help_text() -> String {
    format!("Réglages AudioRelay :\n\n{}\n\nWindows : AudioRelay le règle tout seul (bouton « Reconfigurer »).\nDiscord : Paramètres > Voix et vidéo.", devices::setup_table())
}

fn on_command(hwnd: HWND, id: usize) {
    match id {
        ID_STATS => show_status(),
        ID_PAUSE => {
            with_ctx(|c| {
                let p = !c.app.link.paused.load(Ordering::Relaxed);
                c.app.link.paused.store(p, Ordering::Relaxed);
                refresh(c);
            });
        }
        ID_AUTOSTART => settings::set_autostart(!settings::autostart_enabled()),
        ID_LOCAL => {
            with_ctx(|c| {
                let on = !c.app.audio.local_enabled.load(Ordering::Relaxed);
                c.app.audio.local_enabled.store(on, Ordering::Relaxed);
                let mut s = c.app.settings.lock().unwrap();
                s.cfg.set("local_mode", if on { "1" } else { "0" });
                s.save();
                drop(s);
                refresh(c);
            });
        }
        ID_RECEIVER_ANY..=ID_RECEIVER_LAST => {
            with_ctx(|c| {
                let name = if id == ID_RECEIVER_ANY { None } else { c.menu_receivers.get(id - ID_RECEIVER_FIRST).cloned() };
                if id != ID_RECEIVER_ANY && name.is_none() {
                    return;
                }
                let mut s = c.app.settings.lock().unwrap();
                s.cfg.set("receiver", name.as_deref().unwrap_or(""));
                s.save();
                drop(s);
                crate::util::log(&format!("Receiver chosen: {}", name.as_deref().unwrap_or("any")));
                c.app.discovery.set_preferred(name);
                // Leave the current one and connect to the choice.
                c.app.link.reconnect.store(true, Ordering::Relaxed);
                refresh(c);
            });
        }
        ID_COMPRESS_FIRST..=ID_COMPRESS_LAST => {
            with_ctx(|c| {
                let mode = audiorelay_core::codec::Mode::from_u8((id - ID_COMPRESS_FIRST) as u8);
                let mut s = c.app.settings.lock().unwrap();
                s.cfg.set("compression", mode.as_config());
                s.save();
                drop(s);
                crate::util::log(&format!("Compression choice: {}", mode.as_config()));
                c.app.link.compress_mode.store(mode as u8, Ordering::Relaxed);
                refresh(c);
            });
        }
        // The network thread sends it; the outcome comes as a notification.
        ID_RESTART => {
            with_ctx(|c| c.app.link.restart.store(true, Ordering::Relaxed));
        }
        ID_PASSWORD => prompt_password(false),
        ID_SETUP_HELP => message_box(&help_text(), false),
        ID_RENAME => {
            // Name the VAC lines (administrator prompt), pick the cables
            // again (driver changed...) and set Windows.
            if devices::needs_rename() && !app::run_elevated_setup() {
                message_box("Renommage des lignes annulé (il faut accepter la demande administrateur). Le reste marche quand même.", false);
            }
            with_ctx(|c| c.app.audio.device_gen.fetch_add(1, Ordering::Relaxed));
            let cables = devices::layout().map(|l| l.describe()).unwrap_or_else(|| "aucun câble virtuel".into());
            if devices::set_windows_defaults() {
                message_box(&format!("AudioRelay est reconfiguré ({cables}).\n\n{}", devices::setup_table()), false);
            } else {
                message_box(&format!("Réglage automatique impossible. À faire à la main :\n\n{}", devices::setup_table()), false);
            }
        }
        ID_UPDATE => {
            let h = hwnd.0 as usize;
            // Reopen the statistics window at the same place after the update.
            let reopen = with_ctx(|c| unsafe {
                let mut r = RECT::default();
                (IsWindowVisible(c.status_hwnd).as_bool() && GetWindowRect(c.status_hwnd, &mut r).is_ok()).then_some(r)
            })
            .flatten()
            .map(|r| format!("{},{},{},{}", r.left, r.top, r.right - r.left, r.bottom - r.top));
            std::thread::spawn(move || {
                let msg = app::check_update(reopen);
                with_update_result(msg);
                unsafe {
                    let _ = PostMessageW(Some(HWND(h as *mut _)), WM_UPDATE_DONE, WPARAM(0), LPARAM(0));
                }
            });
        }
        ID_LOG => {
            let p = crate::util::app_dir().join("audiorelay.log");
            open_url(&p.display().to_string());
        }
        ID_QUIT => unsafe {
            let _ = DestroyWindow(hwnd);
        },
        _ => {}
    }
}

static UPDATE_RESULT: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);
fn with_update_result(m: String) {
    *UPDATE_RESULT.lock().unwrap() = Some(m);
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_TRAY => {
            let ev = (lp.0 & 0xFFFF) as u32;
            match ev {
                WM_RBUTTONUP | WM_CONTEXTMENU => show_menu(hwnd),
                WM_LBUTTONDBLCLK | WM_LBUTTONUP => show_status(),
                _ => {}
            }
            LRESULT(0)
        }
        // Sleep and wake. 4 = PBT_APMSUSPEND, 0x12 = PBT_APMRESUMEAUTOMATIC.
        0x0218 => {
            match wp.0 {
                4 => with_ctx(|c| {
                    let a = &c.app.audio;
                    crate::util::log("Windows goes to sleep: closing the audio devices");
                    a.suspended.store(true, Ordering::Relaxed);
                    a.woke_at.store(0, Ordering::Relaxed);
                    c.wake_in = WAKE_TICKS_UNTOLD;
                    a.device_gen.fetch_add(1, Ordering::Relaxed);
                    // Windows waits for this message: give the audio threads
                    // the time to let go of the headset.
                    let t0 = std::time::Instant::now();
                    while a.local_active.load(Ordering::Relaxed) && t0.elapsed().as_millis() < 1500 {
                        std::thread::sleep(std::time::Duration::from_millis(20));
                    }
                    std::thread::sleep(std::time::Duration::from_millis(150));
                }),
                0x12 => with_ctx(|c| {
                    let a = &c.app.audio;
                    if a.suspended.load(Ordering::Relaxed) {
                        log("Windows woke up: reopening the audio devices in 3 s");
                        a.woke_at.store(now_us(), Ordering::Relaxed);
                        c.wake_in = WAKE_TICKS;
                    }
                }),
                _ => None,
            };
            LRESULT(1)
        }
        WM_COMMAND => {
            on_command(hwnd, (wp.0 & 0xFFFF) as usize);
            LRESULT(0)
        }
        WM_SHOW_STATS => {
            show_status();
            LRESULT(1)
        }
        WM_TIMER => {
            with_ctx(wake_step);
            with_ctx(refresh);
            first_run_checks();
            LRESULT(0)
        }
        WM_UPDATE_DONE => {
            let m = UPDATE_RESULT.lock().unwrap().take().unwrap_or_default();
            if m.is_empty() {
                // New version started: close everything and quit.
                with_ctx(|c| {
                    let _ = DestroyWindow(c.status_hwnd);
                });
                let _ = DestroyWindow(hwnd);
            } else {
                message_box(&m, false);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            with_ctx(|c| {
                let _ = Shell_NotifyIconW(NIM_DELETE, &c.nid);
            });
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => {
            let tc = with_ctx(|c| c.taskbar_created).unwrap_or(0);
            if tc != 0 && msg == tc {
                // Explorer restarted: add the icon again.
                with_ctx(|c| {
                    let _ = Shell_NotifyIconW(NIM_ADD, &c.nid);
                });
                return LRESULT(0);
            }
            DefWindowProcW(hwnd, msg, wp, lp)
        }
    }
}

/// Counts down to the reopening of the audio devices after a sleep.
fn wake_step(c: &mut Ctx) {
    let a = &c.app.audio;
    if !a.suspended.load(Ordering::Relaxed) {
        return;
    }
    c.wake_in = c.wake_in.saturating_sub(1);
    if c.wake_in > 0 {
        return;
    }
    if a.woke_at.load(Ordering::Relaxed) == 0 {
        log("No wake-up message from Windows; reopening anyway");
        a.woke_at.store(now_us(), Ordering::Relaxed);
    }
    a.device_gen.fetch_add(1, Ordering::Relaxed);
    a.suspended.store(false, Ordering::Relaxed);
    log("Audio devices reopened after sleep");
}

/// Asks the AudioRelay that already runs to show its statistics window.
/// Returns false when it does not answer.
pub fn show_running_instance() -> bool {
    unsafe {
        let Ok(h) = FindWindowW(w!("AudioRelayTray"), None) else { return false };
        // Lets it come to the front (we were just started by the user).
        let _ = AllowSetForegroundWindow(ASFW_ANY);
        let mut answer = 0usize;
        SendMessageTimeoutW(h, WM_SHOW_STATS, WPARAM(0), LPARAM(0), SMTO_ABORTIFHUNG, 5_000, Some(&mut answer)).0 != 0
    }
}

/// Things to do once the UI runs: drivers check, renaming, welcome tip,
/// password prompt.
fn first_run_checks() {
    let Some(app) = with_ctx(|c| c.app.clone()) else { return };
    let (missing_shown, welcome_shown, rename_tried) = with_ctx(|c| (c.missing_shown, c.welcome_shown, c.rename_tried)).unwrap();

    if !missing_shown {
        let m = devices::missing();
        // At logon the Windows audio service may still be starting: no
        // cable yet does not mean no driver.
        static SINCE: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
        let waited = SINCE.get_or_init(std::time::Instant::now).elapsed().as_secs();
        if (m.game || m.vbcable) && !app.first_run && waited < 30 {
            return;
        }
        with_ctx(|c| c.missing_shown = true);
        if m.game {
            if ask_yes_no(
                "AudioRelay a besoin de Virtual Audio Cable (câble virtuel rapide).\n\n\
                 Ouvrir la page de téléchargement ? Installez-le, redémarrez le PC, relancez AudioRelay : il règle tout seul le reste.",
            ) {
                open_url(app::VAC_URL);
            }
            return;
        }
        if m.vbcable {
            if ask_yes_no(
                "Pas de micro virtuel : Virtual Audio Cable n'a qu'une ligne.\n\n\
                 Ouvrez « Virtual Audio Cable Control Panel » (menu Démarrer, en administrateur), \
                 mettez Cables = 3, cliquez Set. AudioRelay se règle tout seul ensuite \
                 (ligne 1 Game, 2 Chat, 3 micro). Ça marche aussi avec la version d'essai.\n\n\
                 Sinon : installer VB-CABLE (gratuit) pour le micro. Ouvrir sa page ?",
            ) {
                open_url(app::VB_CABLE_URL);
            }
            return;
        }
    }
    if !rename_tried {
        with_ctx(|c| c.rename_tried = true);
        let done_before = app.settings.lock().unwrap().cfg.get("defaults_set").is_some();
        if !done_before && !devices::missing().game {
            let ok = devices::set_windows_defaults();
            let mut st = app.settings.lock().unwrap();
            st.cfg.set("defaults_set", "1");
            st.cfg.set("welcome_shown", "1");
            st.save();
            drop(st);
            with_ctx(|c| c.welcome_shown = true);
            let head = if ok { "AudioRelay a réglé Windows." } else { "Réglage automatique impossible : faites-le à la main." };
            message_box(&format!("{head}\n\n{}\n\nDiscord : Paramètres > Voix et vidéo.", devices::setup_table()), false);
        }
    }
    if !welcome_shown {
        with_ctx(|c| c.welcome_shown = true);
        let shown_before = app.settings.lock().unwrap().cfg.get_bool("welcome_shown", false);
        if !shown_before {
            let mut st = app.settings.lock().unwrap();
            st.cfg.set("welcome_shown", "1");
            st.save();
            drop(st);
            message_box(&help_text(), false);
        }
    }
    // Password prompt when the Pi needs one.
    let state = app.ui.lock().unwrap().state.clone();
    if let Some(s @ (State::NoPasswordSet | State::WrongPassword)) = &state {
        let already = with_ctx(|c| c.password_prompted_for.as_ref() == Some(s)).unwrap_or(true);
        if !already {
            with_ctx(|c| c.password_prompted_for = Some(s.clone()));
            prompt_password(matches!(s, State::WrongPassword));
        }
    } else if state.as_ref().is_some_and(|s| s.is_connected()) {
        with_ctx(|c| c.password_prompted_for = None);
    }
}

// ---------------------------------------------------------------------------
// Password dialog.

const ID_PW_EDIT: i32 = 100;

unsafe extern "system" fn pw_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_COMMAND => {
            let id = (wp.0 & 0xFFFF) as i32;
            if id == IDOK.0 {
                let edit = GetDlgItem(Some(hwnd), ID_PW_EDIT).unwrap_or_default();
                let mut buf = [0u16; 256];
                let n = GetWindowTextW(edit, &mut buf);
                let s = String::from_utf16_lossy(&buf[..n.max(0) as usize]);
                PW_RESULT.with(|r| *r.borrow_mut() = Some(s));
                let _ = DestroyWindow(hwnd);
            } else if id == IDCANCEL.0 {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

fn prompt_password(wrong: bool) {
    let Some((app, font)) = with_ctx(|c| (c.app.clone(), c.font)) else { return };
    unsafe {
        let hinst: HINSTANCE = GetModuleHandleW(None).unwrap_or_default().into();
        let style = WS_CAPTION | WS_SYSMENU | WS_VISIBLE;
        let (w, h) = (420, 190);
        let x = (GetSystemMetrics(SM_CXSCREEN) - w) / 2;
        let y = (GetSystemMetrics(SM_CYSCREEN) - h) / 2;
        let Ok(dlg) = CreateWindowExW(WS_EX_TOPMOST | WS_EX_DLGMODALFRAME, w!("AudioRelayPassword"), w!("AudioRelay : mot de passe"), style, x, y, w, h, None, None, Some(hinst), None) else {
            return;
        };
        let label = if wrong {
            "Le récepteur a refusé le mot de passe. Tapez celui choisi pendant\n« sudo audiorelay install » sur le Pi (ou dans l'app Android) :"
        } else {
            "Tapez le mot de passe choisi pendant « sudo audiorelay install »\nsur le Pi (ou dans l'app Android) :"
        };
        let lw = wide(label);
        let mk = |ex: WINDOW_EX_STYLE, class: PCWSTR, text: PCWSTR, st: WINDOW_STYLE, x: i32, y: i32, cw: i32, ch: i32, id: i32| {
            let hw = CreateWindowExW(ex, class, text, st | WS_CHILD | WS_VISIBLE, x, y, cw, ch, Some(dlg), Some(HMENU(id as isize as *mut _)), Some(hinst), None).unwrap_or_default();
            SendMessageW(hw, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
            hw
        };
        mk(WINDOW_EX_STYLE(0), w!("STATIC"), PCWSTR(lw.as_ptr()), WINDOW_STYLE(0), 14, 12, 390, 40, 0);
        let edit = mk(WS_EX_CLIENTEDGE, w!("EDIT"), w!(""), WINDOW_STYLE((ES_PASSWORD | ES_AUTOHSCROLL) as u32) | WS_TABSTOP, 14, 60, 380, 26, ID_PW_EDIT);
        mk(WINDOW_EX_STYLE(0), w!("BUTTON"), w!("OK"), WINDOW_STYLE(BS_DEFPUSHBUTTON as u32) | WS_TABSTOP, 214, 104, 85, 28, IDOK.0);
        mk(WINDOW_EX_STYLE(0), w!("BUTTON"), w!("Annuler"), WINDOW_STYLE(BS_PUSHBUTTON as u32) | WS_TABSTOP, 309, 104, 85, 28, IDCANCEL.0);
        let _ = SetForegroundWindow(dlg);
        let _ = windows::Win32::UI::Input::KeyboardAndMouse::SetFocus(Some(edit));
        PW_RESULT.with(|r| *r.borrow_mut() = None);
        let mut msg = MSG::default();
        while IsWindow(Some(dlg)).as_bool() && GetMessageW(&mut msg, None, 0, 0).as_bool() {
            if !IsDialogMessageW(dlg, &msg).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        if msg.message == WM_QUIT {
            PostQuitMessage(msg.wParam.0 as i32);
        }
    }
    let pw = PW_RESULT.with(|r| r.borrow_mut().take());
    if let Some(p) = pw.filter(|p| !p.is_empty()) {
        let key = app.settings.lock().unwrap().set_password(&p);
        app.link.set_key(key);
        log("Password updated");
    }
}

// ---------------------------------------------------------------------------
// Statistics window.

const ID_COPY: usize = 1001;
const ID_UPDATE_BTN: usize = 1002;
const ID_RECONF_BTN: usize = 1003;
const ID_RESTART_BTN: usize = 1004;
/// Left edge and width of the buttons: copy, update, reconfigure, restart.
const BUTTONS: [(i32, i32); 4] = [(6, 190), (202, 130), (338, 130), (474, 220)];
static STATUS_RESTART: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);
static STATUS_RECONF: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);
static STATUS_UPDATE: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);
const COPY_BAR: i32 = 36;
static STATUS_COPY: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

/// Puts `text` on the clipboard (CF_UNICODETEXT).
unsafe fn set_clipboard(hwnd: HWND, text: &str) -> bool {
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData};
    use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
    let w = wide(&text.replace("\r\n", "\n").replace('\n', "\r\n"));
    if OpenClipboard(Some(hwnd)).is_err() {
        return false;
    }
    let _ = EmptyClipboard();
    let ok = match GlobalAlloc(GMEM_MOVEABLE, w.len() * 2) {
        Ok(h) => {
            let p = GlobalLock(h) as *mut u16;
            if !p.is_null() {
                std::ptr::copy_nonoverlapping(w.as_ptr(), p, w.len());
                let _ = GlobalUnlock(h);
                // 13 = CF_UNICODETEXT. The clipboard owns the memory now.
                SetClipboardData(13, Some(HANDLE(h.0))).is_ok()
            } else {
                false
            }
        }
        Err(_) => false,
    };
    let _ = CloseClipboard();
    ok
}

/// Statistics + the end of the log, for pasting into a message.
fn copy_report(hwnd: HWND) {
    let Some(mut text) = with_ctx(|c| status_text(&c.app)) else { return };
    let log = std::fs::read_to_string(crate::util::app_dir().join("audiorelay.log")).unwrap_or_default();
    let lines: Vec<&str> = log.lines().collect();
    text.push_str("\r\nJOURNAL (fin)\r\n");
    for l in &lines[lines.len().saturating_sub(60)..] {
        text.push_str(l);
        text.push_str("\r\n");
    }
    let ok = unsafe { set_clipboard(hwnd, &text) };
    if !ok {
        message_box("Copie impossible (presse-papiers occupé). Réessayez.", false);
    }
}

unsafe extern "system" fn status_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_SIZE => {
            let w = (lp.0 & 0xFFFF) as i32;
            let h = ((lp.0 >> 16) & 0xFFFF) as i32;
            let copy = STATUS_COPY.load(Ordering::Relaxed);
            if copy != 0 {
                let _ = MoveWindow(HWND(copy as *mut _), BUTTONS[0].0, 4, BUTTONS[0].1, COPY_BAR - 8, true);
            }
            let upd = STATUS_UPDATE.load(Ordering::Relaxed);
            if upd != 0 {
                let _ = MoveWindow(HWND(upd as *mut _), BUTTONS[1].0, 4, BUTTONS[1].1, COPY_BAR - 8, true);
            }
            let rc = STATUS_RECONF.load(Ordering::Relaxed);
            if rc != 0 {
                let _ = MoveWindow(HWND(rc as *mut _), BUTTONS[2].0, 4, BUTTONS[2].1, COPY_BAR - 8, true);
            }
            let rs = STATUS_RESTART.load(Ordering::Relaxed);
            if rs != 0 {
                let _ = MoveWindow(HWND(rs as *mut _), BUTTONS[3].0, 4, BUTTONS[3].1, COPY_BAR - 8, true);
            }
            let edit = STATUS_EDIT.load(Ordering::Relaxed);
            if edit != 0 {
                let _ = MoveWindow(HWND(edit as *mut _), 0, COPY_BAR, w, (h - COPY_BAR).max(0), true);
            }
            LRESULT(0)
        }
        WM_COMMAND if (wp.0 & 0xFFFF) == ID_COPY => {
            copy_report(hwnd);
            LRESULT(0)
        }
        WM_COMMAND if (wp.0 & 0xFFFF) == ID_UPDATE_BTN => {
            if let Some(tray) = with_ctx(|c| c.hwnd) {
                on_command(tray, ID_UPDATE);
            }
            LRESULT(0)
        }
        WM_COMMAND if (wp.0 & 0xFFFF) == ID_RECONF_BTN => {
            if let Some(tray) = with_ctx(|c| c.hwnd) {
                on_command(tray, ID_RENAME);
            }
            LRESULT(0)
        }
        WM_COMMAND if (wp.0 & 0xFFFF) == ID_RESTART_BTN => {
            if let Some(tray) = with_ctx(|c| c.hwnd) {
                on_command(tray, ID_RESTART);
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = ShowWindow(hwnd, SW_HIDE);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

fn register_class(name: PCWSTR, proc_: WNDPROC, hinst: HINSTANCE) {
    unsafe {
        let wc = WNDCLASSW {
            lpfnWndProc: proc_,
            hInstance: hinst,
            lpszClassName: name,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hbrBackground: HBRUSH((COLOR_BTNFACE.0 + 1) as isize as *mut _),
            hIcon: LoadIconW(Some(hinst), PCWSTR(1 as *const u16)).or_else(|_| LoadIconW(None, IDI_APPLICATION)).unwrap_or_default(),
            ..Default::default()
        };
        RegisterClassW(&wc);
    }
}

pub fn run(app: Arc<App>) {
    unsafe {
        let hinst: HINSTANCE = GetModuleHandleW(None).unwrap_or_default().into();
        register_class(w!("AudioRelayTray"), Some(wndproc), hinst);
        register_class(w!("AudioRelayStatus"), Some(status_proc), hinst);
        register_class(w!("AudioRelayPassword"), Some(pw_proc), hinst);

        let Ok(hwnd) = CreateWindowExW(WINDOW_EX_STYLE(0), w!("AudioRelayTray"), w!("AudioRelay"), WS_OVERLAPPED, 0, 0, 0, 0, None, None, Some(hinst), None) else {
            message_box("Impossible de créer la fenêtre AudioRelay.", true);
            return;
        };
        let font = CreateFontW(-15, 0, 0, 0, FW_NORMAL.0 as i32, 0, 0, 0, DEFAULT_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, CLEARTYPE_QUALITY, FIXED_PITCH.0 as u32, w!("Consolas"));
        let ui_font = CreateFontW(-14, 0, 0, 0, FW_NORMAL.0 as i32, 0, 0, 0, DEFAULT_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, CLEARTYPE_QUALITY, 0, w!("Segoe UI"));
        let status_hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("AudioRelayStatus"),
            w!("AudioRelay : statistiques"),
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            760,
            620,
            None,
            None,
            Some(hinst),
            None,
        )
        .unwrap_or_default();
        let status_edit = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("EDIT"),
            w!(""),
            WS_CHILD | WS_VISIBLE | WS_VSCROLL | WINDOW_STYLE((ES_MULTILINE | ES_READONLY | ES_AUTOVSCROLL) as u32),
            0,
            0,
            740,
            580,
            Some(status_hwnd),
            None,
            Some(hinst),
            None,
        )
        .unwrap_or_default();
        SendMessageW(status_edit, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
        STATUS_EDIT.store(status_edit.0 as isize, Ordering::Relaxed);
        let copy_btn = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("BUTTON"),
            w!("Copier (stats + journal)"),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP,
            BUTTONS[0].0,
            4,
            BUTTONS[0].1,
            COPY_BAR - 8,
            Some(status_hwnd),
            Some(HMENU(ID_COPY as isize as *mut _)),
            Some(hinst),
            None,
        )
        .unwrap_or_default();
        SendMessageW(copy_btn, WM_SETFONT, Some(WPARAM(ui_font.0 as usize)), Some(LPARAM(1)));
        STATUS_COPY.store(copy_btn.0 as isize, Ordering::Relaxed);
        let upd_btn = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("BUTTON"),
            w!("Mettre à jour"),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP,
            BUTTONS[1].0,
            4,
            BUTTONS[1].1,
            COPY_BAR - 8,
            Some(status_hwnd),
            Some(HMENU(ID_UPDATE_BTN as isize as *mut _)),
            Some(hinst),
            None,
        )
        .unwrap_or_default();
        SendMessageW(upd_btn, WM_SETFONT, Some(WPARAM(ui_font.0 as usize)), Some(LPARAM(1)));
        STATUS_UPDATE.store(upd_btn.0 as isize, Ordering::Relaxed);
        let rc_btn = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("BUTTON"),
            w!("Reconfigurer"),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP,
            BUTTONS[2].0,
            4,
            BUTTONS[2].1,
            COPY_BAR - 8,
            Some(status_hwnd),
            Some(HMENU(ID_RECONF_BTN as isize as *mut _)),
            Some(hinst),
            None,
        )
        .unwrap_or_default();
        SendMessageW(rc_btn, WM_SETFONT, Some(WPARAM(ui_font.0 as usize)), Some(LPARAM(1)));
        STATUS_RECONF.store(rc_btn.0 as isize, Ordering::Relaxed);
        let rs_btn = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("BUTTON"),
            w!("Redémarrer le récepteur"),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP,
            BUTTONS[3].0,
            4,
            BUTTONS[3].1,
            COPY_BAR - 8,
            Some(status_hwnd),
            Some(HMENU(ID_RESTART_BTN as isize as *mut _)),
            Some(hinst),
            None,
        )
        .unwrap_or_default();
        SendMessageW(rs_btn, WM_SETFONT, Some(WPARAM(ui_font.0 as usize)), Some(LPARAM(1)));
        STATUS_RESTART.store(rs_btn.0 as isize, Ordering::Relaxed);

        let icons = [make_icon(IconColor::Green), make_icon(IconColor::Orange), make_icon(IconColor::Red), make_icon(IconColor::Grey)];
        let mut nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: 1,
            uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
            uCallbackMessage: WM_TRAY,
            hIcon: icons[IconColor::Orange as usize],
            ..Default::default()
        };
        fill_wide(&mut nid.szTip, "AudioRelay");
        let _ = Shell_NotifyIconW(NIM_ADD, &nid);
        let taskbar_created = RegisterWindowMessageW(w!("TaskbarCreated"));

        CTX.with(|c| {
            *c.borrow_mut() = Some(Ctx {
                app: app.clone(),
                hwnd,
                nid,
                icons,
                current_icon: IconColor::Orange,
                taskbar_created,
                status_hwnd,
                status_edit,
                status_text: String::new(),
                font: ui_font,
                last_state: None,
                password_prompted_for: None,
                welcome_shown: false,
                missing_shown: false,
                rename_tried: false,
                menu_receivers: Vec::new(),
                update_msg: None,
                wake_in: 0,
            })
        });
        let _ = SetTimer(Some(hwnd), TIMER_ID, 500, None);
        // After an update: the statistics window was open, reopen it there.
        let args: Vec<String> = std::env::args().collect();
        if let Some(i) = args.iter().position(|a| a == "--show-stats") {
            let v: Vec<i32> = args.get(i + 1).map(|s| s.split(',').filter_map(|x| x.parse().ok()).collect()).unwrap_or_default();
            if v.len() == 4 {
                let _ = SetWindowPos(status_hwnd, None, v[0], v[1], v[2], v[3], SWP_NOZORDER);
            }
            show_status();
        }

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        let _ = with_ctx(|c| (c.hwnd, c.update_msg.take()));
        CTX.with(|c| *c.borrow_mut() = None);
    }
}
