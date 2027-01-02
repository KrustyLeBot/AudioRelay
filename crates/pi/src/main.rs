//! `audiorelay`: AudioRelay server for the Raspberry Pi and Synology NAS.

#[cfg(target_os = "linux")]
mod alsa;
#[cfg(target_os = "linux")]
mod beacons;
#[cfg(target_os = "linux")]
mod cards;
#[cfg(target_os = "linux")]
mod fakepc;
#[cfg(target_os = "linux")]
mod mixer;
#[cfg(target_os = "linux")]
mod install;
#[cfg(target_os = "linux")]
mod nas;
#[cfg(target_os = "linux")]
mod server;
#[cfg(target_os = "linux")]
mod sysinfo;
#[cfg(target_os = "linux")]
mod tone;

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("audiorelay (Raspberry Pi server) only runs on Linux.");
    std::process::exit(1);
}

#[cfg(target_os = "linux")]
const HELP: &str = "AudioRelay — casque USB sans fil relayé par le réseau local

Usage : audiorelay <commande>

  install     installe le service (à lancer avec sudo, demande le mot de passe)
  update      télécharge la dernière version et redémarre le service (sudo)
  status      état : casque détecté, PC connectés, latence, Wi-Fi, CPU
  password    change le mot de passe (sudo)
  devices     liste les cartes son USB et l'acheminement choisi
  tone        joue des bips sur Game puis Chat (arrêter le service avant)
  uninstall   supprime le service et la configuration (sudo)
  version     affiche la version

  run         lance le service au premier plan (utilisé par systemd)
              --null-audio : sans carte son (test)
  fakepc      client de test : --server <ip[:port]> --password <mdp> --seconds <n>
              --compressed : envoie le son compressé (comme en Wi-Fi faible)
              --restart : demande au récepteur de redémarrer après 2 s
";

#[cfg(target_os = "linux")]
fn main() {
    use audiorelay_core::auth;

    let args: Vec<String> = std::env::args().skip(1).collect();
    let cmd = args.first().map(|s| s.as_str()).unwrap_or("help");
    let flag = |name: &str| args.iter().any(|a| a == name);
    let opt = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned();

    let result: std::io::Result<()> = match cmd {
        "run" => {
            let c = install::load_config();
            let key = c.get("key").and_then(auth::key_from_hex).or_else(|| {
                std::env::var("AUDIORELAY_PASSWORD").ok().filter(|p| !p.is_empty()).map(|p| auth::derive_key(&p))
            });
            let profiles = std::fs::read_to_string(install::profiles_path()).unwrap_or_else(|_| cards::DEFAULT_PROFILES.to_string());
            let name = c.get("name").map(|s| s.to_string()).unwrap_or_else(|| {
                let h = sysinfo::hostname();
                if nas::is_nas() { nas::network_name(&h) } else { h }
            });
            let settings = server::Settings {
                key,
                port: opt("--port").and_then(|p| p.parse().ok()).unwrap_or_else(|| c.get_or("port", audiorelay_core::proto::DEFAULT_PORT)),
                name,
                packet_us: opt("--packet-us").and_then(|v| v.parse().ok()).unwrap_or_else(|| c.get_or("packet_us", 2500u32)).clamp(1000, 5000),
                alsa_period_us: opt("--period-us").and_then(|v| v.parse().ok()).unwrap_or_else(|| c.get_or("alsa_period_us", 1000u32)).clamp(500, 20_000),
                alsa_periods: if nas::is_nas() { nas::output_periods(c.get_or("alsa_periods", 0)) } else { c.get_or("alsa_periods", 3u32).clamp(2, 8) },
                max_extra_periods: if nas::is_nas() { nas::MAX_EXTRA_PERIODS } else { 2 },
                mic_periods: if nas::is_nas() { nas::MIC_PERIODS } else { 4 },
                jitter_min_us: c.get_or("jitter_min_us", 500u32).min(40_000),
                profiles,
                realtime: !flag("--no-realtime"),
                null_audio: flag("--null-audio"),
            };
            server::run(settings)
        }
        "nas-run" => nas::run(&args[1..]),
        "install" => install::install(),
        "uninstall" => install::uninstall(),
        "update" => install::update(),
        "password" => install::password(),
        "roam" => install::roam_watch(),
        "tune" => {
            install::tune(true);
            Ok(())
        }
        "status" => {
            let active = std::process::Command::new("systemctl")
                .args(["is-active", "audiorelay"])
                .output()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .unwrap_or_else(|_| "inconnu".into());
            println!("Service         : {active}");
            match std::fs::read_to_string(server::STATUS_PATH) {
                Ok(s) => print!("{s}"),
                Err(_) => println!("(pas d'état disponible : le service tourne-t-il ? journalctl -u audiorelay)"),
            }
            Ok(())
        }
        "devices" => {
            let profiles = std::fs::read_to_string(install::profiles_path()).unwrap_or_else(|_| cards::DEFAULT_PROFILES.to_string());
            let cards_found = cards::usb_cards();
            if cards_found.is_empty() {
                println!("Aucune carte son USB détectée.");
            }
            for c in &cards_found {
                println!("Carte {} : {} (USB {}) — sorties {:?}, entrées {:?}", c.index, c.name, c.usb_id, c.playback, c.capture);
            }
            match cards::detect(&profiles) {
                Some(h) => println!(
                    "Acheminement : Game → hw:{},{} ({} canaux), Chat → {}, micro → {}",
                    h.card,
                    h.game.device,
                    h.game.channels,
                    h.chat.as_ref().map(|c| format!("hw:{},{} ({} canaux)", h.card, c.device, c.channels)).unwrap_or("mixé dans Game".into()),
                    h.mic.as_ref().map(|m| format!("hw:{},{} ({} canal, {} Hz)", h.card, m.device, m.channels, m.rate)).unwrap_or("aucun".into())
                ),
                None => println!("Aucun casque utilisable (ou carte occupée par le service : sudo systemctl stop audiorelay)."),
            }
            Ok(())
        }
        "tone" => {
            let profiles = std::fs::read_to_string(install::profiles_path()).unwrap_or_else(|_| cards::DEFAULT_PROFILES.to_string());
            tone::run(&profiles)
        }
        "fakepc" => fakepc::run(fakepc::Options {
            server: opt("--server"),
            password: opt("--password").unwrap_or_default(),
            seconds: opt("--seconds").and_then(|s| s.parse().ok()).unwrap_or(10),
            json: flag("--quiet"),
            compressed: flag("--compressed"),
            restart: flag("--restart"),
        }),
        "version" | "--version" | "-V" => {
            println!("audiorelay {} ({}, protocole {})", audiorelay_core::version_string(), install::ASSET, audiorelay_core::proto::PROTOCOL_VERSION);
            Ok(())
        }
        _ => {
            print!("{HELP}");
            Ok(())
        }
    };
    if let Err(e) = result {
        eprintln!("Erreur : {e}");
        std::process::exit(1);
    }
}
