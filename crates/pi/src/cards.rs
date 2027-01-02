//! USB sound card detection and headset profiles.
//!
//! A headset dongle usually shows up as one ALSA card with one or two
//! playback devices (Game, Chat) and a capture device (microphone). The
//! Arctis 7 exposes `hw:X,0` (mono Chat + mic) and `hw:X,1` (stereo Game).
//!
//! Routing is decided per card:
//! 1. an entry in the profiles file (`usb_id = game:D chat:D mic:D`),
//! 2. otherwise: two playback devices → the first stereo one is Game, the
//!    other is Chat; one playback device → Chat is mixed into it.

use crate::alsa::{self, Direction};
use audiorelay_core::proto::SAMPLE_RATE;
use std::path::Path;

pub const DEFAULT_PROFILES: &str = "\
# AudioRelay headset profiles.
#
# One line per USB device:  <vendor>:<product> = game:<dev> [chat:<dev>] [mic:<dev>]
# <dev> is the ALSA device number on the card (see `aplay -l` / `arecord -l`).
# Without a line here, AudioRelay guesses: with two playback devices, the first
# stereo one is Game and the other is Chat; with a single one, Chat is mixed into it.
# Use `chat:none` to force mixing Chat into Game, `mic:none` to ignore a mic.
#
# Examples (SteelSeries Arctis 7, 2017 and 2019 models):
# 1038:1260 = game:1 chat:0 mic:0
# 1038:12ad = game:1 chat:0 mic:0
";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Output {
    pub device: u32,
    pub channels: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Input {
    pub device: u32,
    pub channels: u32,
    pub rate: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Headset {
    pub card: u32,
    pub name: String,
    pub usb_id: String,
    pub game: Output,
    /// `None`: Chat is mixed into Game.
    pub chat: Option<Output>,
    pub mic: Option<Input>,
}

impl Headset {
    pub fn route_label(&self) -> String {
        let mut s = String::from(if self.chat.is_some() { "Game + Chat séparés" } else { "Game + Chat mixés" });
        s.push_str(if self.mic.is_some() { " + micro" } else { ", sans micro" });
        s
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ProfileEntry {
    pub game: Option<u32>,
    /// Some(None) = forced "none".
    pub chat: Option<Option<u32>>,
    pub mic: Option<Option<u32>>,
}

pub fn parse_profiles(text: &str) -> Vec<(String, ProfileEntry)> {
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        let Some((id, rest)) = line.split_once('=') else { continue };
        let mut e = ProfileEntry::default();
        for tok in rest.split_whitespace() {
            let Some((k, v)) = tok.split_once(':') else { continue };
            let val = if v == "none" { None } else { v.parse::<u32>().ok() };
            match k {
                "game" => e.game = val,
                "chat" => e.chat = Some(val),
                "mic" => e.mic = Some(val),
                _ => {}
            }
        }
        out.push((id.trim().to_lowercase(), e));
    }
    out
}

/// Raw description of a card from /proc/asound.
#[derive(Debug, Clone, Default)]
pub struct CardInfo {
    pub index: u32,
    pub name: String,
    pub usb_id: String,
    pub playback: Vec<u32>,
    pub capture: Vec<u32>,
}

/// PCM devices of a card, from the names in `/dev/snd` (`pcmC0D1p`).
fn pcm_nodes(dev: &Path, card: u32) -> (Vec<u32>, Vec<u32>) {
    let (mut playback, mut capture) = (Vec::new(), Vec::new());
    let prefix = format!("pcmC{card}D");
    for e in std::fs::read_dir(dev).into_iter().flatten().flatten() {
        let n = e.file_name().to_string_lossy().to_string();
        let Some(rest) = n.strip_prefix(&prefix) else { continue };
        if let Some(d) = rest.strip_suffix('p').and_then(|d| d.parse().ok()) {
            playback.push(d);
        } else if let Some(d) = rest.strip_suffix('c').and_then(|d| d.parse().ok()) {
            capture.push(d);
        }
    }
    (playback, capture)
}

/// Lists USB cards from `/proc/asound` (`root`) and `/dev/snd` (`dev`).
pub fn list_usb_cards(root: &Path, dev: &Path) -> Vec<CardInfo> {
    let mut out = Vec::new();
    let Ok(text) = std::fs::read_to_string(root.join("cards")) else { return out };
    for line in text.lines() {
        // " 1 [Arctis7        ]: USB-Audio - SteelSeries Arctis 7"
        let t = line.trim_start();
        let Some(idx) = t.split_whitespace().next().and_then(|s| s.parse::<u32>().ok()) else { continue };
        if !t.contains("USB-Audio") {
            continue;
        }
        let name = t.split_once(" - ").map(|(_, n)| n.trim().to_string()).unwrap_or_default();
        let dir = root.join(format!("card{idx}"));
        let usb_id = std::fs::read_to_string(dir.join("usbid")).unwrap_or_default().trim().to_lowercase();
        let mut playback = Vec::new();
        let mut capture = Vec::new();
        if let Ok(rd) = std::fs::read_dir(&dir) {
            for e in rd.flatten() {
                let n = e.file_name().to_string_lossy().to_string();
                if let Some(rest) = n.strip_prefix("pcm") {
                    let (num, kind) = rest.split_at(rest.len().saturating_sub(1));
                    if let Ok(d) = num.parse::<u32>() {
                        match kind {
                            "p" => playback.push(d),
                            "c" => capture.push(d),
                            _ => {}
                        }
                    }
                }
            }
        }
        // Kernels built without CONFIG_SND_VERBOSE_PROCFS have no pcm*
        // directories there.
        if playback.is_empty() && capture.is_empty() {
            (playback, capture) = pcm_nodes(dev, idx);
        }
        playback.sort();
        capture.sort();
        out.push(CardInfo { index: idx, name, usb_id, playback, capture });
    }
    out
}

/// Picks the routing for a card. `probe_out` / `probe_in` give the channel
/// range of a device (injected so that tests do not need hardware).
pub fn plan(
    card: &CardInfo,
    profiles: &[(String, ProfileEntry)],
    probe_out: &dyn Fn(u32) -> Option<(u32, u32)>,
    probe_in: &dyn Fn(u32) -> Option<Input>,
) -> Option<Headset> {
    if card.playback.is_empty() {
        return None;
    }
    let prof = profiles.iter().find(|(id, _)| *id == card.usb_id).map(|(_, p)| p.clone()).unwrap_or_default();
    // Guess: Game is the first device that plays stereo. On a real Arctis 7
    // device 0 is the mono Chat output and device 1 the stereo Game output;
    // taking device 0 for Game played Game in mono and Chat on the stereo
    // output.
    let stereo = |d: &u32| probe_out(*d).is_some_and(|(_, hi)| hi >= 2);
    let guess = card.playback.iter().copied().find(|d| stereo(d)).unwrap_or(card.playback[0]);
    let game_dev = prof.game.filter(|d| card.playback.contains(d)).unwrap_or(guess);
    let chat_dev = match prof.chat {
        Some(forced) => forced.filter(|d| card.playback.contains(d) && *d != game_dev),
        None => card.playback.iter().copied().find(|d| *d != game_dev),
    };
    let out_for = |d: u32, prefer_stereo: bool| -> Option<Output> {
        let (lo, hi) = probe_out(d)?;
        let ch = if prefer_stereo && lo <= 2 && hi >= 2 { 2 } else if lo <= 1 && hi >= 1 && !prefer_stereo { 1 } else if lo <= 2 && hi >= 2 { 2 } else { lo };
        Some(Output { device: d, channels: ch })
    };
    let game = out_for(game_dev, true)?;
    let chat = chat_dev.and_then(|d| out_for(d, false));
    let mic_dev = match prof.mic {
        Some(forced) => forced.filter(|d| card.capture.contains(d)),
        None => card.capture.first().copied(),
    };
    let mic = mic_dev.and_then(probe_in);
    Some(Headset {
        card: card.index,
        name: if card.name.is_empty() { format!("Carte USB {}", card.index) } else { card.name.clone() },
        usb_id: card.usb_id.clone(),
        game,
        chat,
        mic,
    })
}

/// Finds the microphone format: mono if possible, at the native rate
/// (48 kHz preferred, otherwise the highest standard rate offered).
pub fn probe_mic(card: u32, device: u32) -> Option<Input> {
    let caps = alsa::probe(card, device, Direction::Capture).ok()?;
    let channels = if caps.channels.0 <= 1 { 1 } else { caps.channels.0 };
    for rate in [SAMPLE_RATE, 44_100, 32_000, 24_000, 22_050, 16_000, 11_025, 8_000] {
        if alsa::supports_rate(card, device, Direction::Capture, channels, rate) {
            return Some(Input { device, channels, rate });
        }
    }
    None
}

pub fn probe_output(card: u32, device: u32) -> Option<(u32, u32)> {
    let caps = alsa::probe(card, device, Direction::Playback).ok()?;
    Some(caps.channels)
}

pub fn usb_cards() -> Vec<CardInfo> {
    list_usb_cards(Path::new("/proc/asound"), Path::new("/dev/snd"))
}

/// Why no headset is usable, for the log.
pub fn explain_missing() -> String {
    let cards = usb_cards();
    if cards.is_empty() {
        return "no USB sound card".into();
    }
    let mut v = Vec::new();
    for c in &cards {
        if c.playback.is_empty() {
            v.push(format!("card {} ({}): no playback device", c.index, c.name));
        }
        for d in &c.playback {
            let why = match alsa::probe(c.index, *d, Direction::Playback) {
                Ok(_) => "ok".to_string(),
                Err(e) => e.to_string(),
            };
            v.push(format!("{}: {why}", alsa::device_path(c.index, *d, Direction::Playback)));
        }
    }
    v.join(", ")
}

/// Detects the first usable USB headset.
pub fn detect(profiles_text: &str) -> Option<Headset> {
    let profiles = parse_profiles(profiles_text);
    for card in usb_cards() {
        let c = card.index;
        let h = plan(&card, &profiles, &|d| probe_output(c, d), &|d| probe_mic(c, d));
        if h.is_some() {
            return h;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn arctis() -> CardInfo {
        CardInfo { index: 1, name: "SteelSeries Arctis 7".into(), usb_id: "1038:12ad".into(), playback: vec![0, 1], capture: vec![0] }
    }
    fn mic(d: u32) -> Option<Input> {
        Some(Input { device: d, channels: 1, rate: 48_000 })
    }

    #[test]
    fn two_outputs_guess() {
        let h = plan(&arctis(), &[], &|d| Some(if d == 0 { (2, 2) } else { (1, 2) }), &mic).unwrap();
        assert_eq!(h.game, Output { device: 0, channels: 2 });
        assert_eq!(h.chat, Some(Output { device: 1, channels: 1 }));
        assert_eq!(h.mic.as_ref().unwrap().device, 0);
        assert_eq!(h.route_label(), "Game + Chat séparés + micro");
    }

    #[test]
    fn real_arctis_7_mono_chat_first() {
        // As seen on a real dongle: device 0 mono (Chat), device 1 stereo (Game).
        let h = plan(&arctis(), &[], &|d| Some(if d == 0 { (1, 1) } else { (2, 2) }), &mic).unwrap();
        assert_eq!(h.game, Output { device: 1, channels: 2 });
        assert_eq!(h.chat, Some(Output { device: 0, channels: 1 }));
        assert_eq!(h.mic.as_ref().unwrap().device, 0);
    }

    #[test]
    fn single_output_no_mic() {
        let c = CardInfo { index: 2, name: "Generic".into(), usb_id: "1234:5678".into(), playback: vec![0], capture: vec![] };
        let h = plan(&c, &[], &|_| Some((2, 2)), &mic).unwrap();
        assert!(h.chat.is_none() && h.mic.is_none());
        assert_eq!(h.route_label(), "Game + Chat mixés, sans micro");
    }

    #[test]
    fn profile_overrides() {
        let p = parse_profiles("# x\n1038:12AD = game:1 chat:0 mic:none # swapped\n");
        let h = plan(&arctis(), &p, &|_| Some((2, 2)), &mic).unwrap();
        assert_eq!(h.game.device, 1);
        assert_eq!(h.chat.unwrap().device, 0);
        assert!(h.mic.is_none());
        let p = parse_profiles("1038:12ad = game:0 chat:none\n");
        let h = plan(&arctis(), &p, &|_| Some((2, 2)), &mic).unwrap();
        assert!(h.chat.is_none());
    }

    #[test]
    fn mono_only_game_device() {
        let c = CardInfo { playback: vec![0], ..arctis() };
        let h = plan(&c, &[], &|_| Some((1, 1)), &mic).unwrap();
        assert_eq!(h.game.channels, 1);
    }

    #[test]
    fn reads_proc_asound() {
        let dir = std::env::temp_dir().join(format!("ar-proc-{}", std::process::id()));
        let card = dir.join("card1");
        std::fs::create_dir_all(card.join("pcm0p")).unwrap();
        std::fs::create_dir_all(card.join("pcm1p")).unwrap();
        std::fs::create_dir_all(card.join("pcm0c")).unwrap();
        std::fs::write(card.join("usbid"), "1038:12ad\n").unwrap();
        std::fs::write(
            dir.join("cards"),
            " 0 [ALSA           ]: bcm2835_alsa - bcm2835 ALSA\n                      bcm2835 ALSA\n 1 [Arctis7        ]: USB-Audio - SteelSeries Arctis 7\n                      SteelSeries SteelSeries Arctis 7 at usb-20980000.usb-1.2, full speed\n",
        )
        .unwrap();
        let cards = list_usb_cards(&dir, &dir.join("none"));
        // Same card on a kernel without the pcm* directories.
        for n in ["pcm0p", "pcm1p", "pcm0c"] {
            std::fs::remove_dir(card.join(n)).unwrap();
        }
        let dev = dir.join("snd");
        std::fs::create_dir_all(&dev).unwrap();
        for n in ["controlC1", "pcmC1D0c", "pcmC1D0p", "pcmC1D1p", "pcmC10D3p", "timer"] {
            std::fs::write(dev.join(n), "").unwrap();
        }
        let bare = list_usb_cards(&dir, &dev);
        std::fs::remove_dir_all(&dir).ok();
        assert_eq!((&bare[0].playback, &bare[0].capture), (&vec![0, 1], &vec![0]));
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0].index, 1);
        assert_eq!(cards[0].name, "SteelSeries Arctis 7");
        assert_eq!(cards[0].playback, vec![0, 1]);
        assert_eq!(cards[0].capture, vec![0]);
    }
}
