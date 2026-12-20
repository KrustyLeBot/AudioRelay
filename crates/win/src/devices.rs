//! Finds the VB-Audio virtual cables and gives them AudioRelay names.
//!
//! Cable layout (two driver packs from vb-audio.com):
//!
//! | VB-Audio endpoint               | AudioRelay role                         |
//! |---------------------------------|-----------------------------------------|
//! | CABLE-A Input   (playback)      | "AudioRelay Game"  – default output     |
//! | CABLE-B Input   (playback)      | "AudioRelay Chat"  – Discord output     |
//! | CABLE Output    (recording)     | "AudioRelay Mic"   – default microphone |
//! | CABLE Input     (playback)      | internal: we play the headset mic here  |
//! | CABLE-A/B Output (recording)    | internal, unused                        |
//!
//! Without VB-CABLE A+B (a paid "donationware" pack), the free VB-Audio
//! Hi-Fi Cable can play the Game role; Chat is then mixed into Game
//! (Discord set to the Game output) and the headset ChatMix dial has no
//! effect.
//!
//! Game and Chat are captured with WASAPI loopback on the playback side, which
//! taps the Windows mixer directly (the cable's own buffer adds nothing).
//! Endpoint IDs never change, so Windows and Discord keep their defaults.

use crate::util::{log, wide};
use windows::core::{Interface, PWSTR};
use windows::Win32::Devices::FunctionDiscovery::{
    PKEY_Device_DeviceDesc, PKEY_Device_FriendlyName,
};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::StructuredStorage::{
    PropVariantClear, PropVariantToStringAlloc, PROPVARIANT,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoTaskMemFree, CLSCTX_ALL, STGM_READ, STGM_READWRITE,
};
use windows::Win32::System::Variant::VT_LPWSTR;
use windows::Win32::UI::Shell::SHStrDupW;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Game,
    Chat,
    /// Playback endpoint whose recording twin is the virtual microphone.
    MicSink,
    /// The recording endpoint applications use as microphone.
    MicSource,
    InternalA,
    InternalB,
    /// Free alternative for Game: VB-Audio Hi-Fi Cable.
    GameAlt,
    InternalAlt,
}

#[allow(dead_code)]
impl Role {
    pub fn new_name(self) -> &'static str {
        match self {
            Role::Game => "AudioRelay Game",
            Role::Chat => "AudioRelay Chat",
            Role::MicSource => "AudioRelay Mic",
            Role::MicSink => "AudioRelay interne (micro)",
            Role::InternalA => "AudioRelay interne (Game)",
            Role::InternalB => "AudioRelay interne (Chat)",
            Role::GameAlt => "AudioRelay Game",
            Role::InternalAlt => "AudioRelay interne (Game)",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Endpoint {
    pub id: String,
    pub name: String,
    pub desc: String,
    pub render: bool,
}

/// Classifies an endpoint by its description / friendly name, before or
/// after renaming.
pub fn classify(e: &Endpoint) -> Option<Role> {
    if vac_line(e).is_some() {
        return None;
    }
    let n = format!("{} | {}", e.desc, e.name).to_lowercase();
    let has = |s: &str| n.contains(&s.to_lowercase());
    // The driver's interface name, in the last parentheses of the friendly
    // name ("Game (VB-Audio Virtual Cable A)"), survives a rename in the
    // Windows sound settings: check it first.
    let iface = e
        .name
        .rfind('(')
        .map(|i| e.name[i + 1..].trim_end_matches(')').trim().to_lowercase())
        .unwrap_or_default();
    // The "In 16ch" variants share the interface name: leave them out.
    let multi = has("16ch") || has("in 16");
    if iface.starts_with("vb-audio") && !multi {
        let role = if iface.contains("hi-fi") {
            Some(if e.render {
                Role::GameAlt
            } else {
                Role::InternalAlt
            })
        } else if iface.ends_with(" cable a") {
            Some(if e.render {
                Role::Game
            } else {
                Role::InternalA
            })
        } else if iface.ends_with(" cable b") {
            Some(if e.render {
                Role::Chat
            } else {
                Role::InternalB
            })
        } else if iface == "vb-audio virtual cable" {
            Some(if e.render {
                Role::MicSink
            } else {
                Role::MicSource
            })
        } else {
            None
        };
        if role.is_some() {
            return role;
        }
    }
    if e.render {
        if has("Hi-Fi Cable") {
            Some(Role::GameAlt)
        } else if has("AudioRelay Game") || has("CABLE-A Input") {
            Some(Role::Game)
        } else if has("AudioRelay Chat") || has("CABLE-B Input") {
            Some(Role::Chat)
        } else if has("AudioRelay interne (micro)")
            || has("CABLE Input") && has("VB-Audio Virtual Cable")
        {
            Some(Role::MicSink)
        } else {
            None
        }
    } else if has("Hi-Fi Cable") {
        Some(Role::InternalAlt)
    } else if has("AudioRelay Mic") || (has("CABLE Output") && has("VB-Audio Virtual Cable")) {
        Some(Role::MicSource)
    } else if has("AudioRelay interne (Game)") || has("CABLE-A Output") {
        Some(Role::InternalA)
    } else if has("AudioRelay interne (Chat)") || has("CABLE-B Output") {
        Some(Role::InternalB)
    } else {
        None
    }
}

pub fn enumerator() -> windows::core::Result<IMMDeviceEnumerator> {
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
}

unsafe fn pwstr_to_string(p: PWSTR) -> String {
    if p.is_null() {
        return String::new();
    }
    let s = p.to_string().unwrap_or_default();
    CoTaskMemFree(Some(p.0 as *const _));
    s
}

unsafe fn prop_string(
    store: &windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore,
    key: &windows::Win32::Foundation::PROPERTYKEY,
) -> String {
    match store.GetValue(key) {
        Ok(mut pv) => {
            let s = PropVariantToStringAlloc(&pv)
                .map(|p| pwstr_to_string(p))
                .unwrap_or_default();
            let _ = PropVariantClear(&mut pv);
            s
        }
        Err(_) => String::new(),
    }
}

/// All active endpoints of both directions.
pub fn list() -> Vec<Endpoint> {
    let mut out = Vec::new();
    let Ok(en) = enumerator() else { return out };
    for (flow, render) in [(eRender, true), (eCapture, false)] {
        unsafe {
            let Ok(col) = en.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE) else {
                continue;
            };
            let n = col.GetCount().unwrap_or(0);
            for i in 0..n {
                let Ok(dev) = col.Item(i) else { continue };
                let id = dev.GetId().map(|p| pwstr_to_string(p)).unwrap_or_default();
                let (name, desc) = match dev.OpenPropertyStore(STGM_READ) {
                    Ok(st) => (
                        prop_string(&st, &PKEY_Device_FriendlyName),
                        prop_string(&st, &PKEY_Device_DeviceDesc),
                    ),
                    Err(_) => Default::default(),
                };
                out.push(Endpoint {
                    id,
                    name,
                    desc,
                    render,
                });
            }
        }
    }
    out
}

/// Virtual Audio Cable line number ("Line 2 (Virtual Audio Cable)" → 2).
pub fn vac_line(e: &Endpoint) -> Option<u32> {
    let iface = e
        .name
        .rfind('(')
        .map(|i| e.name[i + 1..].trim_end_matches(')').trim().to_lowercase())
        .unwrap_or_default();
    if !iface.contains("virtual audio cable") {
        return None;
    }
    let src = if e.desc.is_empty() {
        e.name.as_str()
    } else {
        e.desc.as_str()
    };
    let digits: String = src
        .chars()
        .skip_while(|c| !c.is_ascii_digit())
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse().ok().or(Some(1))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CableKind {
    /// Virtual Audio Cable (EuMus): small blocks on the recording side.
    Vac,
    /// VB-Audio cables.
    Vb,
}

/// Which endpoints AudioRelay uses, picked from what is installed.
#[derive(Debug, Clone)]
pub struct Layout {
    pub kind: CableKind,
    /// Number of VAC lines (0 with VB-Audio).
    pub vac_lines: usize,
    /// Where games play (Windows default output).
    pub game: Endpoint,
    /// Recording side of the Game cable (faster capture with VAC).
    pub game_rec: Option<Endpoint>,
    /// Where Discord plays; `None` = mixed into Game.
    pub chat: Option<Endpoint>,
    pub chat_rec: Option<Endpoint>,
    /// AudioRelay plays the headset mic here...
    pub mic_sink: Option<Endpoint>,
    /// ...and apps record it here (Windows default input).
    pub mic_source: Option<Endpoint>,
}

/// Picks the layout:
/// - VAC with 3+ lines: Line 1 Game, Line 2 Chat, Line 3 microphone.
/// - VAC with 2 lines: Line 1 Game, Line 2 Chat, microphone on VB-CABLE
///   (or, without it, Chat mixed into Game and Line 2 for the microphone).
/// - VAC with 1 line: Game and Chat on Line 1, microphone on VB-CABLE.
/// - No VAC: VB-CABLE A (or Hi-Fi Cable) Game, B Chat, VB-CABLE microphone.
pub fn layout_from(eps: &[Endpoint]) -> Option<Layout> {
    let find = |r: Role| eps.iter().find(|e| classify(e) == Some(r)).cloned();
    let vb_mic = (find(Role::MicSink), find(Role::MicSource));
    let line = |n: u32, render: bool| {
        eps.iter()
            .find(|e| e.render == render && vac_line(e) == Some(n))
            .cloned()
    };
    let mut lines: Vec<u32> = eps
        .iter()
        .filter(|e| e.render)
        .filter_map(vac_line)
        .collect();
    lines.sort_unstable();
    lines.dedup();
    if let Some(&first) = lines.first() {
        let l = |i: usize| lines.get(i).copied();
        let game = line(first, true)?;
        let (chat_n, mic_n) = match (lines.len(), vb_mic.0.is_some() && vb_mic.1.is_some()) {
            (n, _) if n >= 3 => (l(1), l(2)),
            (2, true) => (l(1), None),
            (2, false) => (None, l(1)),
            _ => (None, None),
        };
        let (mic_sink, mic_source) = match mic_n {
            Some(n) => (line(n, true), line(n, false)),
            None => vb_mic,
        };
        return Some(Layout {
            kind: CableKind::Vac,
            vac_lines: lines.len(),
            game_rec: line(first, false),
            chat: chat_n.and_then(|n| line(n, true)),
            chat_rec: chat_n.and_then(|n| line(n, false)),
            game,
            mic_sink,
            mic_source,
        });
    }
    let (game, game_rec) = match find(Role::Game) {
        Some(g) => (g, find(Role::InternalA)),
        None => (find(Role::GameAlt)?, find(Role::InternalAlt)),
    };
    let chat = find(Role::Chat);
    Some(Layout {
        kind: CableKind::Vb,
        vac_lines: 0,
        game,
        game_rec,
        chat_rec: chat.as_ref().and_then(|_| find(Role::InternalB)),
        chat,
        mic_sink: vb_mic.0,
        mic_source: vb_mic.1,
    })
}

pub fn layout() -> Option<Layout> {
    layout_from(&list())
}

impl Layout {
    /// One line for the statistics window.
    pub fn describe(&self) -> String {
        match self.kind {
            CableKind::Vac => format!(
                "Virtual Audio Cable, {} ligne(s){}{}",
                self.vac_lines,
                if self.chat.is_none() {
                    ", Chat mélangé dans Game"
                } else {
                    ""
                },
                match &self.mic_source {
                    Some(m) if vac_line(m).is_none() => ", micro sur VB-CABLE",
                    Some(_) => "",
                    None => ", pas de micro virtuel",
                }
            ),
            CableKind::Vb => format!(
                "VB-Audio{}",
                if self.chat.is_none() {
                    ", Chat mélangé dans Game"
                } else {
                    ""
                }
            ),
        }
    }
}

pub fn find(role: Role) -> Option<Endpoint> {
    list().into_iter().find(|e| classify(e) == Some(role))
}

/// A headset plugged straight into this PC (passthrough / local mode).
#[derive(Debug, Clone)]
pub struct LocalHeadset {
    pub game: Endpoint,
    /// Separate chat output (the Arctis "Chat" channel), if any.
    pub chat: Option<Endpoint>,
    pub mic: Option<Endpoint>,
}

/// Picks the local headset among `eps`: endpoints whose name contains one of
/// the comma-separated `filter` words (default "arctis"), never a VB cable.
pub fn pick_local(eps: &[Endpoint], filter: &str) -> Option<LocalHeadset> {
    let words: Vec<String> = filter
        .split(',')
        .map(|w| w.trim().to_lowercase())
        .filter(|w| !w.is_empty())
        .collect();
    let matches = |e: &Endpoint| {
        let n = format!("{} | {}", e.desc, e.name).to_lowercase();
        classify(e).is_none()
            && !n.contains("vb-audio")
            && words.iter().any(|w| n.contains(w.as_str()))
    };
    let lower = |e: &Endpoint| format!("{} | {}", e.desc, e.name).to_lowercase();
    let outs: Vec<&Endpoint> = eps.iter().filter(|e| e.render && matches(e)).collect();
    let ins: Vec<&Endpoint> = eps.iter().filter(|e| !e.render && matches(e)).collect();
    let chat = outs
        .iter()
        .find(|e| lower(e).contains("chat"))
        .map(|e| (*e).clone());
    let game = outs
        .iter()
        .find(|e| lower(e).contains("game"))
        .or_else(|| {
            outs.iter()
                .find(|e| Some(&e.id) != chat.as_ref().map(|c| &c.id))
        })
        .or(outs.first())
        .map(|e| (*e).clone())?;
    let chat = chat.filter(|c| c.id != game.id);
    Some(LocalHeadset {
        game,
        chat,
        mic: ins.first().map(|e| (*e).clone()),
    })
}

pub fn find_local(filter: &str) -> Option<LocalHeadset> {
    pick_local(&list(), filter)
}

pub fn device_by_id(id: &str) -> windows::core::Result<IMMDevice> {
    let en = enumerator()?;
    let w = wide(id);
    unsafe { en.GetDevice(&w) }
}

pub struct Missing {
    /// No virtual microphone (VB-CABLE, or a third VAC line).
    pub vbcable: bool,
    /// No cable for Game at all.
    pub game: bool,
}

/// What is missing for a working setup.
pub fn missing() -> Missing {
    match layout() {
        Some(l) => Missing {
            vbcable: l.mic_sink.is_none() || l.mic_source.is_none(),
            game: false,
        },
        None => Missing {
            vbcable: find(Role::MicSink).is_none() || find(Role::MicSource).is_none(),
            game: true,
        },
    }
}

/// Short device name as Windows lists it ("CABLE-A Input").
fn short(e: &Endpoint) -> String {
    if e.desc.is_empty() {
        e.name.clone()
    } else {
        e.desc.clone()
    }
}

/// What to pick in Windows and Discord, with the names as this PC shows them.
pub struct Plan {
    pub windows_out: Option<Endpoint>,
    pub windows_in: Option<Endpoint>,
    pub discord_out: Option<Endpoint>,
}

pub fn plan() -> Plan {
    match layout() {
        Some(l) => Plan {
            discord_out: l.chat.clone().or_else(|| Some(l.game.clone())),
            windows_out: Some(l.game),
            windows_in: l.mic_source,
        },
        None => Plan {
            windows_out: None,
            windows_in: find(Role::MicSource),
            discord_out: None,
        },
    }
}

/// The 4-line table shown to the user.
pub fn setup_table() -> String {
    let p = plan();
    let n = |e: &Option<Endpoint>| {
        e.as_ref()
            .map(short)
            .unwrap_or_else(|| "(pilote manquant)".into())
    };
    // Same device for every role: Discord can stay on « Par défaut ».
    let same = p.discord_out.as_ref().map(|e| &e.id) == p.windows_out.as_ref().map(|e| &e.id);
    if same {
        return format!(
            "Windows sortie  →  {}\nWindows entrée  →  {}\nDiscord sortie  →  Par défaut\nDiscord micro  →  Par défaut",
            n(&p.windows_out),
            n(&p.windows_in)
        );
    }
    format!(
        "Windows sortie  →  {}\nWindows entrée  →  {}\nDiscord sortie  →  {}\nDiscord micro  →  {}",
        n(&p.windows_out),
        n(&p.windows_in),
        n(&p.discord_out),
        n(&p.windows_in)
    )
}

/// Sets the Windows default devices (no administrator rights needed):
/// output = Game, communications output = Chat, input (all roles) = Mic.
/// Uses the IPolicyConfig interface that the Sound control panel uses.
pub fn set_windows_defaults() -> bool {
    let p = plan();
    let mut ok = true;
    if let Some(g) = &p.windows_out {
        ok &= set_default(&g.id, &[eConsole, eMultimedia]);
    }
    if let Some(c) = &p.discord_out {
        ok &= set_default(&c.id, &[eCommunications]);
    }
    if let Some(m) = &p.windows_in {
        ok &= set_default(&m.id, &[eConsole, eMultimedia, eCommunications]);
    }
    log(&format!(
        "Windows default devices set: {}",
        if ok { "ok" } else { "partly failed" }
    ));
    ok
}

/// Default-device roles that do not point at the AudioRelay cables, in
/// French for the user ("sortie", "sortie communication", ...).
pub fn wrong_defaults() -> Vec<&'static str> {
    let p = plan();
    let mut out = Vec::new();
    let Ok(en) = enumerator() else { return out };
    let checks: [(EDataFlow, ERole, &Option<Endpoint>, &'static str); 4] = [
        (eRender, eConsole, &p.windows_out, "sortie"),
        (
            eRender,
            eCommunications,
            &p.discord_out,
            "sortie communication",
        ),
        (eCapture, eConsole, &p.windows_in, "entrée"),
        (
            eCapture,
            eCommunications,
            &p.windows_in,
            "entrée communication",
        ),
    ];
    for (flow, role, want, label) in checks {
        let Some(want) = want else { continue };
        let cur = unsafe {
            en.GetDefaultAudioEndpoint(flow, role)
                .and_then(|d| d.GetId())
                .map(|p| pwstr_to_string(p))
        }
        .unwrap_or_default();
        if cur != want.id {
            out.push(label);
        }
    }
    out
}

/// Current Windows default endpoint ids (output and input, all roles).
pub fn defaults() -> Vec<String> {
    let mut out = Vec::new();
    let Ok(en) = enumerator() else { return out };
    for flow in [eRender, eCapture] {
        for role in [eConsole, eCommunications] {
            if let Ok(d) = unsafe { en.GetDefaultAudioEndpoint(flow, role) } {
                if let Ok(id) = unsafe { d.GetId() } {
                    out.push(unsafe { pwstr_to_string(id) });
                }
            }
        }
    }
    out
}

fn set_default(id: &str, roles: &[ERole]) -> bool {
    use std::ffi::c_void;
    use windows::core::{IUnknown, GUID, HRESULT, PCWSTR};
    // CLSID_PolicyConfigClient / IID_IPolicyConfig (Windows 7 and later).
    const CLSID: GUID = GUID::from_u128(0x870af99c_171d_4f9e_af0d_e63df40c2bc9);
    const IID: GUID = GUID::from_u128(0xf8679f50_850a_41cf_9c72_430f290290c8);
    unsafe {
        let unk: IUnknown = match CoCreateInstance(&CLSID, None, CLSCTX_ALL) {
            Ok(u) => u,
            Err(e) => {
                log(&format!("PolicyConfig unavailable: {e}"));
                return false;
            }
        };
        let mut p: *mut c_void = std::ptr::null_mut();
        if unk.query(&IID, &mut p).is_err() || p.is_null() {
            log("IPolicyConfig not supported");
            return false;
        }
        // vtable: 3 IUnknown methods, then GetMixFormat, GetDeviceFormat,
        // ResetDeviceFormat, SetDeviceFormat, GetProcessingPeriod,
        // SetProcessingPeriod, GetShareMode, SetShareMode, GetPropertyValue,
        // SetPropertyValue, SetDefaultEndpoint (index 13).
        let vtbl = *(p as *const *const usize);
        type SetDefault = unsafe extern "system" fn(*mut c_void, PCWSTR, ERole) -> HRESULT;
        type Release = unsafe extern "system" fn(*mut c_void) -> u32;
        let set: SetDefault = std::mem::transmute(*vtbl.add(13));
        let release: Release = std::mem::transmute(*vtbl.add(2));
        let w = wide(id);
        let mut ok = true;
        for r in roles {
            let hr = set(p, PCWSTR(w.as_ptr()), *r);
            if hr.is_err() {
                log(&format!("SetDefaultEndpoint({id}, {}) failed: {hr:?}", r.0));
                ok = false;
            }
        }
        release(p);
        ok
    }
}

/// AudioRelay names for the Virtual Audio Cable lines of `l`. The line
/// number stays in the name, so `vac_line` still finds it after renaming.
pub fn vac_names(l: &Layout, eps: &[Endpoint]) -> Vec<(String, String)> {
    if l.kind != CableKind::Vac {
        return Vec::new();
    }
    let n_of = |e: &Option<Endpoint>| e.as_ref().and_then(vac_line);
    let (game, chat, mic) = (vac_line(&l.game), n_of(&l.chat), n_of(&l.mic_source));
    let mut out = Vec::new();
    for e in eps {
        let Some(n) = vac_line(e) else { continue };
        let role = if Some(n) == game {
            if e.render {
                "Game"
            } else {
                "interne Game"
            }
        } else if Some(n) == chat {
            if e.render {
                "Chat"
            } else {
                "interne Chat"
            }
        } else if Some(n) == mic {
            if e.render {
                "interne micro"
            } else {
                "Micro"
            }
        } else {
            continue;
        };
        let name = format!("AudioRelay {role} (ligne {n})");
        if e.desc != name {
            out.push((e.id.clone(), name));
        }
    }
    out
}

/// True when some VAC line does not carry its AudioRelay name yet.
pub fn needs_rename() -> bool {
    let eps = list();
    layout_from(&eps).is_some_and(|l| !vac_names(&l, &eps).is_empty())
}

/// Renames the cable endpoints (needs administrator rights). Returns the
/// number renamed.
pub fn rename_all() -> usize {
    let eps = list();
    let Some(l) = layout_from(&eps) else { return 0 };
    let mut n = 0;
    for (id, name) in vac_names(&l, &eps) {
        match rename(&id, &name) {
            Ok(()) => {
                n += 1;
                log(&format!("Renamed {id} to '{name}'"));
            }
            Err(err) => log(&format!("Cannot rename {id}: {err}")),
        }
    }
    n
}

fn rename(id: &str, name: &str) -> windows::core::Result<()> {
    unsafe {
        let dev = device_by_id(id)?;
        let store = dev.OpenPropertyStore(STGM_READWRITE)?;
        let mut pv = PROPVARIANT::default();
        let s = SHStrDupW(&wide(name))?;
        (*pv.Anonymous.Anonymous).vt = VT_LPWSTR;
        (*pv.Anonymous.Anonymous).Anonymous.pwszVal = s;
        let r = store
            .SetValue(&PKEY_Device_DeviceDesc, &pv)
            .and_then(|_| store.Commit());
        let _ = PropVariantClear(&mut pv);
        r
    }
}

#[allow(dead_code)]
fn _iface_check(d: &IMMDevice) -> windows::core::Result<IAudioClient> {
    unsafe { d.Activate::<IAudioClient>(CLSCTX_ALL, None) }.and_then(|c| c.cast())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ep(name: &str, desc: &str, render: bool) -> Endpoint {
        Endpoint {
            id: String::new(),
            name: name.into(),
            desc: desc.into(),
            render,
        }
    }

    #[test]
    fn classifies_vb_cables() {
        assert_eq!(
            classify(&ep(
                "CABLE-A Input (VB-Audio Cable A)",
                "CABLE-A Input",
                true
            )),
            Some(Role::Game)
        );
        assert_eq!(
            classify(&ep(
                "CABLE-B Input (VB-Audio Cable B)",
                "CABLE-B Input",
                true
            )),
            Some(Role::Chat)
        );
        assert_eq!(
            classify(&ep(
                "CABLE Input (VB-Audio Virtual Cable)",
                "CABLE Input",
                true
            )),
            Some(Role::MicSink)
        );
        assert_eq!(
            classify(&ep(
                "CABLE Output (VB-Audio Virtual Cable)",
                "CABLE Output",
                false
            )),
            Some(Role::MicSource)
        );
        assert_eq!(
            classify(&ep(
                "AudioRelay Game (VB-Audio Cable A)",
                "AudioRelay Game",
                true
            )),
            Some(Role::Game)
        );
        assert_eq!(
            classify(&ep(
                "AudioRelay Mic (VB-Audio Virtual Cable)",
                "AudioRelay Mic",
                false
            )),
            Some(Role::MicSource)
        );
        assert_eq!(
            classify(&ep("Speakers (Realtek(R) Audio)", "Speakers", true)),
            None
        );
        assert_eq!(
            classify(&ep(
                "Hi-Fi Cable Input (VB-Audio Hi-Fi Cable)",
                "Hi-Fi Cable Input",
                true
            )),
            Some(Role::GameAlt)
        );
        assert_eq!(
            classify(&ep(
                "Hi-Fi Cable Output (VB-Audio Hi-Fi Cable)",
                "Hi-Fi Cable Output",
                false
            )),
            Some(Role::InternalAlt)
        );
        assert_eq!(
            classify(&ep(
                "AudioRelay Game (VB-Audio Hi-Fi Cable)",
                "AudioRelay Game",
                true
            )),
            Some(Role::GameAlt)
        );
        // Renamed by hand in the Windows sound settings.
        assert_eq!(
            classify(&ep("Game (VB-Audio Virtual Cable A)", "Game", true)),
            Some(Role::Game)
        );
        assert_eq!(
            classify(&ep("Discord (VB-Audio Virtual Cable B)", "Discord", true)),
            Some(Role::Chat)
        );
        assert_eq!(
            classify(&ep("Truc (VB-Audio Virtual Cable B)", "Truc", false)),
            Some(Role::InternalB)
        );
        assert_eq!(
            classify(&ep(
                "Micro casque (VB-Audio Virtual Cable)",
                "Micro casque",
                false
            )),
            Some(Role::MicSource)
        );
        assert_eq!(
            classify(&ep(
                "Haut-parleurs (VB-Audio Virtual Cable)",
                "Haut-parleurs",
                true
            )),
            Some(Role::MicSink)
        );
        assert_eq!(
            classify(&ep(
                "CABLE In 16ch (VB-Audio Virtual Cable)",
                "CABLE In 16ch",
                true
            )),
            None
        );
        assert_eq!(
            classify(&ep(
                "CABLE-A In 16ch (VB-Audio Virtual Cable A)",
                "CABLE-A In 16ch",
                true
            )),
            None
        );
        assert_eq!(
            classify(&ep(
                "CABLE-B In 16ch (VB-Audio Virtual Cable B)",
                "CABLE-B In 16ch",
                true
            )),
            None
        );
    }

    fn ids(mut v: Vec<Endpoint>) -> Vec<Endpoint> {
        for (i, e) in v.iter_mut().enumerate() {
            e.id = i.to_string();
        }
        v
    }

    #[test]
    fn picks_vac_layout() {
        let vb = vec![
            ep("CABLE Input (VB-Audio Virtual Cable)", "CABLE Input", true),
            ep(
                "CABLE Output (VB-Audio Virtual Cable)",
                "CABLE Output",
                false,
            ),
        ];
        let vac = |n: u32| {
            vec![
                ep(
                    &format!("Line {n} (Virtual Audio Cable)"),
                    &format!("Line {n}"),
                    true,
                ),
                ep(
                    &format!("Line {n} (Virtual Audio Cable)"),
                    &format!("Line {n}"),
                    false,
                ),
            ]
        };
        // One line (trial / Lite) + VB-CABLE: Game+Chat on Line 1, mic on VB.
        let l = layout_from(&ids([vb.clone(), vac(1)].concat())).unwrap();
        assert_eq!(l.kind, CableKind::Vac);
        assert_eq!(l.game.id, "2");
        assert_eq!(l.game_rec.unwrap().id, "3");
        assert!(l.chat.is_none());
        assert_eq!(l.mic_sink.unwrap().id, "0");
        assert_eq!(l.mic_source.unwrap().id, "1");
        // Three lines: Game, Chat, Mic all on VAC.
        let l = layout_from(&ids([vb.clone(), vac(1), vac(2), vac(3)].concat())).unwrap();
        assert_eq!(l.vac_lines, 3);
        assert_eq!(l.chat.unwrap().id, "4");
        assert_eq!(l.mic_sink.unwrap().id, "6");
        assert_eq!(l.mic_source.unwrap().id, "7");
        // Two lines, no VB-CABLE: Chat mixed, mic on Line 2.
        let l = layout_from(&ids([vac(1), vac(2)].concat())).unwrap();
        assert!(l.chat.is_none());
        assert_eq!(l.mic_source.unwrap().id, "3");
        // VB-Audio only.
        let l = layout_from(&ids(vec![
            ep("CABLE-A Input (VB-Audio Cable A)", "CABLE-A Input", true),
            ep("CABLE-B Input (VB-Audio Cable B)", "CABLE-B Input", true),
            vb[0].clone(),
            vb[1].clone(),
        ]))
        .unwrap();
        assert_eq!(l.kind, CableKind::Vb);
        assert_eq!(l.chat.unwrap().id, "1");
        assert!(layout_from(&vb).is_none());
        assert_eq!(
            classify(&ep("Line 1 (Virtual Audio Cable)", "Line 1", true)),
            None
        );
    }

    #[test]
    fn vac_names_keep_the_line_number() {
        let vac = |_n: u32, desc: &str| {
            vec![
                ep(&format!("{desc} (Virtual Audio Cable)"), desc, true),
                ep(&format!("{desc} (Virtual Audio Cable)"), desc, false),
            ]
        };
        let eps = ids([vac(1, "Line 1"), vac(2, "Line 2"), vac(3, "Line 3")].concat());
        let l = layout_from(&eps).unwrap();
        let names = vac_names(&l, &eps);
        assert_eq!(names.len(), 6);
        assert!(names.contains(&("0".into(), "AudioRelay Game (ligne 1)".into())));
        assert!(names.contains(&("5".into(), "AudioRelay Micro (ligne 3)".into())));
        // After renaming: same layout, nothing left to rename.
        let renamed: Vec<Endpoint> = eps
            .iter()
            .map(|e| {
                let n = names
                    .iter()
                    .find(|(id, _)| *id == e.id)
                    .map(|(_, n)| n.clone())
                    .unwrap_or(e.desc.clone());
                Endpoint {
                    name: format!("{n} (Virtual Audio Cable)"),
                    desc: n,
                    ..e.clone()
                }
            })
            .collect();
        let l2 = layout_from(&renamed).unwrap();
        assert_eq!(l2.game.id, "0");
        assert_eq!(l2.chat.as_ref().unwrap().id, "2");
        assert_eq!(l2.mic_source.as_ref().unwrap().id, "5");
        assert!(vac_names(&l2, &renamed).is_empty());
    }

    #[test]
    fn finds_local_arctis() {
        let mut eps = vec![
            ep("CABLE-A Input (VB-Audio Cable A)", "CABLE-A Input", true),
            ep("Haut-parleurs (Realtek(R) Audio)", "Haut-parleurs", true),
            ep(
                "Casque pour communication (SteelSeries Arctis 7 Chat)",
                "Casque pour communication",
                true,
            ),
            ep(
                "Haut-parleurs (SteelSeries Arctis 7 Game)",
                "Haut-parleurs",
                true,
            ),
            ep(
                "Microphone (SteelSeries Arctis 7 Chat)",
                "Microphone",
                false,
            ),
        ];
        for (i, e) in eps.iter_mut().enumerate() {
            e.id = i.to_string();
        }
        let h = pick_local(&eps, "arctis").unwrap();
        assert_eq!(h.game.id, "3");
        assert_eq!(h.chat.unwrap().id, "2");
        assert_eq!(h.mic.unwrap().id, "4");
        assert!(pick_local(&eps[..2], "arctis").is_none());
        // One output only: it is Game, no separate Chat.
        let h = pick_local(&eps[..3], "arctis").unwrap();
        assert_eq!(h.game.id, "2");
        assert!(h.chat.is_none());
        assert!(pick_local(&eps, "").is_none());
    }
}
