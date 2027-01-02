//! `audiorelay tone`: a beep on Game, then on Chat, straight to the dongle.
//! No network and no PC involved: tells a silent headset output from a
//! fault in the service. The service must be stopped (it holds the card).

use crate::alsa::{Direction, Pcm, XferError};
use crate::cards::{self, Output};
use audiorelay_core::proto::SAMPLE_RATE;
use std::io;
use std::time::Instant;

const SECONDS: u32 = 4;

/// Interleaved sine at a quarter of full scale, one beep every half second.
fn beep(from: u32, frames: u32, channels: u32, hz: f32) -> Vec<i16> {
    let mut v = Vec::with_capacity((frames * channels) as usize);
    for f in from..from + frames {
        let on = f % (SAMPLE_RATE / 2) < SAMPLE_RATE / 4;
        let x = (f as f32 * hz * std::f32::consts::TAU / SAMPLE_RATE as f32).sin();
        let s = if on { (x * 8192.0) as i16 } else { 0 };
        v.extend(std::iter::repeat_n(s, channels as usize));
    }
    v
}

fn play(card: u32, o: &Output, hz: f32) -> io::Result<String> {
    let p = Pcm::open(card, o.device, Direction::Playback, o.channels, SAMPLE_RATE, 48, 8, false)?;
    let total = SECONDS * SAMPLE_RATE;
    let start = Instant::now();
    let (mut done, mut cuts) = (0u32, 0u32);
    while done < total && start.elapsed().as_secs() < SECONDS as u64 + 3 {
        match p.write(&beep(done, 48.min(total - done), o.channels, hz)) {
            Ok(n) => done += n as u32,
            Err(XferError::Again) => std::thread::sleep(std::time::Duration::from_millis(1)),
            Err(XferError::Xrun) => cuts += 1,
            Err(XferError::Fatal(e)) => return Err(e),
        }
    }
    let s = done as f32 / SAMPLE_RATE as f32;
    Ok(format!("{s:.1} s de son acceptées par le casque en {:.1} s, {cuts} coupure(s)", start.elapsed().as_secs_f32()))
}

pub fn run(profiles: &str) -> io::Result<()> {
    let h = cards::detect(profiles)
        .ok_or_else(|| io::Error::other(format!("aucun casque utilisable ({}). Arrêtez d'abord le service : systemctl stop audiorelay", cards::explain_missing())))?;
    match crate::mixer::max_playback(h.card) {
        Ok(c) => println!("Volumes mis à 100 % : {}", c.join(", ")),
        Err(e) => println!("Volumes : {e}"),
    }
    let outputs = [("Game", Some(&h.game), 440.0), ("Chat", h.chat.as_ref(), 880.0)];
    for (name, o, hz) in outputs {
        let Some(o) = o else {
            println!("{name} : pas de sortie séparée");
            continue;
        };
        println!("{name} (hw:{},{}) : bips {} pendant {SECONDS} s...", h.card, o.device, if hz < 500.0 { "graves" } else { "aigus" });
        match play(h.card, o, hz) {
            Ok(r) => println!("  {r}"),
            Err(e) => println!("  échec : {e}"),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn beeps_are_continuous_and_interleaved() {
        let whole = beep(0, 96, 2, 440.0);
        let mut parts = beep(0, 48, 2, 440.0);
        parts.extend(beep(48, 48, 2, 440.0));
        assert_eq!(whole, parts);
        assert!(whole.chunks(2).all(|c| c[0] == c[1]) && whole.iter().any(|s| *s > 8000));
        assert!(beep(SAMPLE_RATE / 4, 48, 1, 440.0).iter().all(|s| *s == 0));
    }
}
