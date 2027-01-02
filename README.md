# AudioRelay

Use a USB wireless headset anywhere in the house. The headset's USB dongle
(today a SteelSeries Arctis 7) is plugged into a Raspberry Pi in the middle of
the house; each Windows PC streams its audio to the Pi over the local network
and gets the headset microphone back, with the lowest latency we can get.

On the PC it behaves like a locally plugged headset: three fixed audio devices
(**Game**, **Chat**, **Mic**) that you choose once as defaults in Windows and
Discord and never touch again, even when the Pi is off.

```
[Desktop PC]  ─┐
               ├── UDP (LAN, Wi-Fi or Ethernet) ──► [Raspberry Pi] ──USB──► headset dongle
[Laptop]      ─┘   ◄────────────── microphone ────
```

- `AudioRelay.exe` (Windows): captures the virtual Game and Chat outputs,
  sends them to the Pi, plays the headset microphone into the virtual Mic.
  Tray icon with the live latency, statistics window, password, autostart.
- `audiorelay` (Raspberry Pi, Linux): systemd service. Receives the audio,
  plays it on the dongle through ALSA directly, captures the dongle's
  microphone and sends it back to every connected PC.
  It also runs on a Synology NAS (see [Synology NAS](#synology-nas)).
- `AudioRelay.apk` (Android, optional): the same receiver as an app, for a
  phone with the dongle plugged in through a USB OTG adapter. Use it instead
  of the Pi (see [Android phone](#android-phone-audiorelayapk)).

The step-by-step setup is at the bottom: **[Tutorial](#tutorial-from-a-blank-raspberry-pi-to-sound-in-the-headset)**.

---

## Features

| | |
|---|---|
| Channels | Game (stereo), Chat (mono, like the Arctis), Mic (mono, native headset rate) |
| Latency target | 10 ms from the PC's audio to "ready to play" on the Pi (5 ms on Ethernet) |
| Audio format | PCM 16-bit, 48 kHz, 2.5 ms packets. While the receiver's Wi-Fi is weak: Opus, 10 ms packets (about 15 times fewer bytes, ~10 ms more latency); menu *Compression du son*: automatic, always, never |
| Several PCs | Both can be connected; the Pi mixes them (integer sum + limiter, no added delay) |
| Discovery | mDNS/DNS-SD `_audiorelay._udp.local` + UDP broadcast beacon every second. No IP address to type anywhere |
| Security | Password set on the Pi at install, typed once on each PC (HMAC challenge/response, the password never travels) |
| Hotplug | Headset dongle can be plugged/unplugged at any time on the Pi |
| Measurements | Live PC→Pi latency (avg/min/max/p99 with breakdown), jitter, losses, ALSA underruns, Pi CPU, Wi-Fi signal, detected headset — in the Windows tray and with `audiorelay status` on the Pi |
| Updates | `sudo audiorelay update` on the Pi, "Rechercher une mise à jour" in the Windows menu |

## How the latency is kept low

PC side
- WASAPI loopback capture straight from the Windows mixer of the Game and Chat
  endpoints (the virtual cable's own buffer is bypassed).
- A silent `IAudioClient3` stream at the endpoint's **minimum engine period**
  keeps the Windows mixer running at its lowest period when the driver allows
  it, and a second, ordinary silent stream keeps the loopback flowing: Windows
  only delivers loopback blocks while an ordinary stream plays, and Game paces
  the packets (without it, Chat alone was never sent).
- Capture thread registered with MMCSS "Pro Audio". A loopback block is sent
  the moment Windows hands it over, marked DSCP EF ("voice"), no
  retransmission.
- The microphone is played into its cable through an **ordinary** shared
  stream. A low-latency (`IAudioClient3`) stream into a Virtual Audio Cable
  line comes out with blocks played out of place (measured with a sine: 22
  glitches per second at a 3 ms period, none with the ordinary 10 ms stream),
  which is heard as crackling. It costs about 10 ms of microphone latency.
- That stream carries `AUDCLNT_STREAMFLAGS_PREVENT_LOOPBACK_CAPTURE`: a
  full-screen share in Discord records every sound of the PC except its own,
  on all outputs, and would otherwise send the voice a second time. Measured
  with a sine on a real PC: gone from such a capture (-14 dB to the noise
  floor), unchanged on the cable's recording side (same level, no glitch).

Network
- UDP, PCM 16-bit 48 kHz, 3 channels upstream (Game L, Game R, Chat mono,
  ≈2.3 Mbit/s), microphone mono downstream. No lossy codec: Opus would add
  ≥5 ms and cost the Pi 1 CPU; at these packet sizes Wi-Fi airtime depends on
  the packet count, not the size. A codec id is reserved in the protocol in
  case measurements ever show bandwidth problems on 2.4 GHz.

Pi side
- Direct ALSA (`hw:` device) through the kernel ioctl interface: no
  PulseAudio, no PipeWire, not even libasound. Short periods (1 ms × 3 by
  default).
- One real-time (`SCHED_FIFO`) audio thread, memory locked, no allocation and
  no blocking lock in the audio loop. The network thread hands packets over
  through a lock-free queue. Integer mixing.
- Adaptive jitter buffer per PC: it measures how early each packet arrives
  compared with the moment it is needed, keeps a small safety margin
  (0.5 ms minimum), grows quickly when packets come late, shrinks slowly when the
  network is calm. The same control loop compensates the clock drift between
  each PC and the headset by dropping or repeating a single sample now and
  then (no resampling, cheap on the Pi 1).
- Lost packets are concealed with a short fade, never retransmitted.

### Measured so far

The CI runs the Pi server (with a simulated sound card) and a fake PC on the
same machine for every commit and records the software latency, i.e. without
Wi-Fi, without the Windows mixer and without the USB dongle:

| Setting (packet / ALSA period) | Average latency PC capture → ready to play |
|---|---|
| 2.5 ms / 1 ms × 3 (default) | ≈ 7 ms |
| 1 ms / 1 ms | ≈ 5 ms |
| 2.5 ms / 2 ms × 2 | ≈ 8 ms |

On the real setup, add the Wi-Fi jitter margin and the Windows mixer period
(shown separately in the statistics window). The headset's own radio link
(≈16 ms for the Arctis 7) comes on top and cannot be reduced.

### How the latency is measured

The PC and the Pi synchronise their clocks continuously (NTP-like pings, the
sample with the smallest round-trip time wins). Each audio packet carries the
PC timestamp of its first sample. For every period it plays, the Pi computes
when the first sample will actually leave the ALSA buffer (now + ALSA delay)
and derives the end-to-end latency in the PC's clock, with the breakdown
(packetising, one-way network, jitter buffer, ALSA buffer). It sends the
statistics back twice per second.

What "the PC timestamp of a sample" means on Windows was measured with
impulses on a real PC (Virtual Audio Cable, mixer at a 1 ms period): the
mixer takes 10 ms at once from an ordinary app, and the loopback hands that
whole block to AudioRelay 0.05 ms later, about 10 ms before a sound card
would start playing it. So a loopback block is timestamped at its arrival
and the 10 ms block size costs nothing: the first packet of a block is
played as soon as the jitter margin allows, the following ones are simply
early. (Until build 28 the first sample was assumed to be one block old,
which overstated every latency figure by about 10 ms.) Apps that render
through the Windows low-latency API (`IAudioClient3`) do not show up in the
10 ms loopback at all; they are only audible on the cable's recording side
(`cable_capture = 1`).

## Decisions taken during development

- **Virtual audio devices on Windows: VB-Audio cables, not our own driver.**
  A Windows audio driver runs in the kernel and Windows 10/11 only load it if
  Microsoft signed it (attestation signing needs a paid EV certificate and a
  Partner Center account). No open-source signed driver offers playback
  devices *and* a microphone that an application can feed. So AudioRelay uses
  the signed VB-Audio drivers, installed once by the user (their licence does
  not allow bundling them in the exe):
  - **VB-CABLE** (free) → the microphone (`CABLE Input` / `CABLE Output`).
  - **VB-CABLE A+B** (donationware, you choose the price in the VB-Audio shop)
    → Game (`CABLE-A Input`) and Chat (`CABLE-B Input`). The headset's
    ChatMix dial then works.
  - Free alternative to A+B: **Hi-Fi Cable** (free) → Game only; Discord then
    plays into Game too (no separate Chat channel, ChatMix has no effect).
  - **Preferred since build 22: Virtual Audio Cable (VAC)**, paid (trial
    available). Windows hands loopback audio over in 10 ms blocks on any
    cable, ahead of time (see "How the latency is measured").
    VAC's recording side has 1 ms blocks but is 13–19 ms slower for ordinary
    apps, so it is only used with `cable_capture = 1` (AudioRelay then
    measures its delay against the loopback and keeps the faster path). Layout: 1 VAC line =
    Game + Chat, mic on VB-CABLE; 3 lines = Game / Chat / Mic.

  The cables keep their original names (an earlier version renamed them; it
  confused more than it helped). On first launch AudioRelay sets the Windows
  default devices itself (no administrator prompt). Endpoint IDs never change,
  so the Windows and Discord defaults stay put. Our own signed driver remains possible
  later without changing anything else.
- **Several PCs:** mixed on the Pi (it costs nothing in latency). The
  microphone is sent to every connected PC.
- **Security:** a password chosen during `sudo audiorelay install` on the Pi,
  typed once in each PC (stored as a derived key). Unknown devices on the LAN
  can neither play sound nor hear the microphone.
- **Pi binaries** are fully static (musl, no libasound), so the same file runs
  on any Raspberry Pi OS version.

## Windows: `AudioRelay.exe`

One exe, no installer.

- First launch: checks the VB-Audio drivers (opens the download page if
  missing), sets the Windows default output, communication output and input,
  enables autostart at logon (`HKCU\...\Run`), shows the 4-line table of
  devices (Windows + Discord), then asks for the receiver password.
- Later launches: silent, tray icon only (Windows 11 hides new icons behind
  the `^` arrow: drag it next to the clock). Launching the exe while it runs
  opens the statistics window of the running one.
- Autostart follows the exe: if you move it, launch it once from its new place.
  *Démarrage automatique* also shows when Windows itself has switched the entry
  off (Task Manager > Startup apps); checking it switches it on again.
- Sleep: the audio devices are closed before the PC sleeps and reopened 3 s
  after it wakes up, the headset once Windows has found it again for good.
- Icon colour: green = connected,
  orange = searching, red = needs attention (password, version), grey = paused.
- Tooltip: `AudioRelay : 9 ms`. Menu (French): connection state, latency,
  detected headset, *Statistiques…*, *Pause*, *Démarrage automatique*,
  *Mot de passe du récepteur…*, *Récepteur* (which one, when several are
  found; automatic = the one the headset is plugged into, and the PC follows
  the headset about 3 s after it moves to another receiver), *Compression du son*, help for the Windows/Discord settings,
  *Reconfigurer (câbles et Windows)*, *Redémarrer le récepteur*,
  *Rechercher une mise à jour*, log, *Quitter*.
- The statistics window has *Copier (stats + journal)*, *Mettre à jour*,
  *Reconfigurer* and *Redémarrer le récepteur*;
  after an update the new version reopens that window where it was.
- *Redémarrer le récepteur* restarts the AudioRelay service on the Pi or NAS
  (not the machine), for example when Chat goes silent. The request is signed
  with the password, and the sound comes back by itself after a few seconds.
  The receiver must be up to date and still connected; the Android app does
  not support it.
- Files: `%APPDATA%\AudioRelay\config.ini` (settings; `server = <ip>` forces an
  address if discovery is blocked) and `audiorelay.log`.
- If the Pi is unreachable, the virtual outputs still accept audio (it is
  dropped) and the microphone is silent. Nothing switches on the Windows side.

### Local mode (headset dongle plugged into the PC)

When the headset's USB dongle is plugged into the PC instead of the receiver,
AudioRelay notices it within a second and plays the Game/Chat cables straight
on the headset (Game on the headset's Game output, Chat on its Chat output),
and the headset microphone into the virtual microphone. Nothing goes over the
network and no setting changes in Windows or Discord. Unplug the dongle and it
goes back to the receiver by itself (Windows defaults are put back on the
cables, in case Windows moved them to the headset).

- On by default; tray menu *Mode local (casque branché sur ce PC)* turns it
  off or on (`local_mode` in `config.ini`).
- The headset is found by name: `local_device = arctis` (comma-separated
  words; change it for another headset).
- Latency: about 8 ms on an Arctis 7 (its smallest exclusive period is 3 ms;
  one period plus 3 ms is kept queued, and the jitter buffer absorbs the
  uneven pace of the Windows blocks). Shown in *Statistiques…* (*Latence
  locale*) and in the tooltip.
- The statistics also show the peak levels of Game left / right and Chat,
  as captured and as played locally, to check a stereo image or a silent
  line at a glance.

## Raspberry Pi: `audiorelay`

```
sudo audiorelay install     # copy to /usr/local/bin, password, systemd service, tuning
audiorelay status           # headset, PCs, latency, Wi-Fi, CPU, underruns
sudo audiorelay update      # download the latest release and restart
sudo audiorelay password    # change the password
audiorelay devices          # USB sound cards found and chosen routing
sudo audiorelay uninstall
journalctl -u audiorelay -f # logs
```

On a mesh Wi-Fi (several access points with one name) Linux keeps the first
access point until its signal is very bad. `install` therefore adds a small
helper service, `audiorelay-roam`: while the signal is under -60 dBm it scans
the current channel every few seconds (mesh access points usually share it,
and such a scan does not interrupt the sound), and asks for a move when
another access point of the same network is 10 dB better. If the network has no
other access point on this channel, it asks for a full scan once a minute (a
short gap in the sound). It does not scan while the signal is good. Its log:
`journalctl -u audiorelay-roam`.

The helper also shortens the cut of each move: ARP requests are repeated every
30 ms instead of every second, and Realtek adapters (rtw88 drivers) stay
powered between two access points thanks to a monitor interface, `ar-awake`
(the driver otherwise restarts the chip, about 1 s over USB). With these
adapters the helper reads the beacons received on `ar-awake` instead of
scanning: it knows the signal of every access point at all times and moves
within a second of another one becoming clearly better.


`install` also disables Wi-Fi power saving (persistently, re-applied at every
start), sets the CPU governor to `performance`, creates the `audiorelay`
system user in the `audio` group and allows real-time priority.

Configuration: `/etc/audiorelay/audiorelay.conf` (restart after editing:
`sudo systemctl restart audiorelay`):

| Key | Default | Meaning |
|---|---|---|
| `packet_us` | 2500 | Packet duration (1000–5000 µs). Smaller = lower latency, more CPU and airtime |
| `alsa_period_us` | 1000 | ALSA period |
| `alsa_periods` | 3 | Periods in the ALSA buffer. 2 = 1 ms less latency, more risk of crackles on a Pi 1 |
| `jitter_min_us` | 500 | Smallest safety margin of the jitter buffer |
| `name` | hostname | Name announced on the network |
| `port` | 47800 | UDP port (the beacon uses 47801) |

### Headset routing and profiles

On plug-in the Pi looks at the USB sound card:

| The headset exposes | Game | Chat | Mic |
|---|---|---|---|
| Two outputs + mic (Arctis 7) | Game output | Chat output (ChatMix works) | headset mic |
| One output + mic | the output | mixed into it | headset mic |
| One output, no mic | the output | mixed into it | silence |
| Nothing plugged | ignored | ignored | silence |

With two playback devices, the first stereo one is Game and the other is Chat
(on the Arctis 7: device 1 is the stereo Game output, device 0 the mono Chat
output). Override per USB id in `/etc/audiorelay/profiles.conf`, for example
`1038:12ad = game:1 chat:0 mic:0`. `audiorelay devices` shows what was found
(`aplay -l` and `arecord -l` show the raw ALSA view).

## Synology NAS

The same program runs on a Synology NAS with DSM 7, with the dongle in one of
its USB ports. It is installed over SSH, without Package Center. Confirmed on a
DS218play (DSM 7.4.1) with an Arctis 7. Not tried yet: an Intel NAS, a reboot,
a DSM update. `scripts/nas-test.sh` checks the installer on an imitation.

`uname -m` tells which file to take: `audiorelay-aarch64` or
`audiorelay-x86_64`. With an administrator account, over SSH:

```
sudo mkdir -p /usr/local/bin
sudo curl -fL -o /usr/local/bin/audiorelay https://github.com/KrustyLeBot/AudioRelay/releases/latest/download/audiorelay-aarch64
sudo chmod 755 /usr/local/bin/audiorelay
sudo /usr/local/bin/audiorelay install
```

The other commands are the same as on the Pi, with the full path:
`sudo /usr/local/bin/audiorelay status | update | password | uninstall`. Logs:
`sudo journalctl -u audiorelay -n 50`. If the DSM firewall is on, allow UDP
47800.

What differs from the Pi:

- DSM ships the USB audio drivers in `/lib/modules` but does not load them: the
  service does it at every start. They always match the installed DSM.
- It writes three things: `/usr/local/bin/audiorelay`,
  `/usr/local/etc/audiorelay/` and the unit
  `/etc/systemd/system/audiorelay.service`. `uninstall` removes them; the
  drivers stay in memory until the next reboot.
- No account is created. A small root process loads the drivers and shares the
  sound devices; the part that talks to the network runs without privileges,
  under the numeric id 47800.
- The Wi-Fi helper and the CPU governor change are left out.
- The output buffer starts at 6 periods instead of 3 (about 3 ms more): the NAS
  holds the USB driver up for a few ms at times. To choose another length, set
  `alsa_periods` to anything but 3 in the configuration file.
- A DSM update may remove the unit. If the service is gone after an update, run
  `install` again (the password is kept if its folder is still there).
- It announces itself as `audiorelay-<NAS name>`, as DSM already uses the plain
  name.

## Android phone: `AudioRelay.apk`

The phone plays the receiver's role: plug the headset dongle into the phone
with a USB OTG adapter, start the app, and the PCs connect to it exactly as
to a Pi (same protocol, same password prompt, same statistics window).

- Android 8.1 or newer (AAudio). Built for 64-bit (`arm64-v8a`) and 32-bit
  (`armeabi-v7a`) ARM phones.
- A foreground service keeps it running with the screen off (notification
  "AudioRelay : 9 ms · 1 PC", with a *Arrêter* button). It holds a wake lock
  and a low-latency Wi-Fi lock, announces itself with mDNS and the broadcast
  beacon, and follows the dongle being plugged / unplugged.
- Audio goes through AAudio in low-latency, exclusive (MMAP) mode when the
  phone allows it, 48 kHz 16-bit, buffer of two bursts that grows by one burst
  after each underrun. The microphone is read in the same callback (the usual
  full-duplex pattern) and sent back to every PC.
- **Starts by itself**: plugging a USB audio device in starts the receiver
  without opening the app (Android asks once whether AudioRelay may open for
  that device), unplugging it stops it. A checkbox in the app turns this off.
- **Chat is mixed into Game** on Android: an app can only rely on one USB
  output, so the Arctis ChatMix dial has no effect here. If the dongle shows
  two USB outputs, *Changer de sortie USB* switches between them.
- **Mono on some headsets**: Android only opens the first USB audio interface
  of a dongle. On the Arctis 7 that is the mono Chat output ("canaux 1" in
  the statistics), so everything is mono on the phone, with or without
  AudioRelay. A Raspberry Pi uses the stereo Game output.
- Without a USB headset the app plays on the phone's default output (handy to
  test the network part) and sends no microphone.
- *Mettre à jour* installs the latest release from inside the app: the APK is
  streamed straight into an Android install session (no file left behind);
  Android asks once for "install unknown apps", then for each install.

### Inside another app: `AudioRelay.aar`

Each release also holds the receiver as an Android library, built by the same
script from the same code. It comes with its permissions, service, screen and
native code, but no launcher icon and no self-update. The host app needs
`minSdk` 27 or more and one line, `implementation(files("libs/AudioRelay.aar"))`,
then uses the `AudioRelay` class:

- `setEnabled(context, true)`: plugging a USB headset in starts the receiver,
  unplugging it stops it. Off by default, and off again with `false`.
- `isEnabled(context)`, `isRunning()`, `hasPassword(context)`, `status()`.
- `openScreen(context)`: AudioRelay's own screen (password, microphone
  permission, settings, statistics).

Do not leave automatic start on in both the standalone app and a host app on
the same phone: they would compete for the headset and the network port.

### Can the Android audio delay be measured?

Yes, mostly. AAudio reports timestamps (`AAudioStream_getTimestamp`): for a
given frame, the time at which it reaches the hardware, i.e. after Android's
mixer, the audio HAL and the USB driver buffers. The app uses them to date
every period it plays, so the latency shown on the PC and in the app includes
an **Android/USB** item measured by Android itself, not guessed. Typical
values: 2–5 ms with exclusive MMAP streams, 10–40 ms on phones that only offer
the legacy path. The app's screen says which one it got ("exclusif (MMAP)" or
"partagé", burst and buffer sizes) and whether the timestamps are real; on a
phone that gives none, the item falls back to the AAudio buffer size and is
marked *estimation*. What nobody can measure is the dongle → headset radio
hop, which is the same with a Pi or a PC.

### Signing

The APK is signed with `android/audiorelay-test.keystore` (password
`audiorelay`), a test key committed on purpose: every CI build uses the same
key, so a new APK installs over the previous one and keeps the settings. Since
the key is public, anyone could sign an "update" with it: fine for a personal
test app, not for a store app.

The APK is built without Gradle by `scripts/build-apk.sh` (Android SDK
build-tools + NDK, as preinstalled on GitHub's runners). The native part is
`crates/android` (engine shared with the Pi: same network thread, jitter
buffer and statistics); the Java part in `android/src` is only the screen and
the service. On a PC, `audiorelay-android-sim` runs that engine with a timer
in place of the AAudio callback, and the CI measures it with the same
end-to-end test as the Pi (≈ 10 ms, assuming two 2 ms bursts queued in
Android).

## Building

```
cargo test                                   # all tests (Windows crate only on Windows)
cargo build --release -p audiorelay-pi --target arm-unknown-linux-musleabihf   # Pi 1 / Zero
cargo build --release -p audiorelay-win --target x86_64-pc-windows-msvc       # on Windows
scripts/e2e-latency.sh target/release/audiorelay   # local end-to-end latency test
```

The Linux targets link with Rust's bundled `rust-lld` (see `.cargo/config.toml`),
no cross toolchain needed. `audiorelay fakepc --server <ip> --password <pw>`
is a test client that behaves like the Windows app and prints the latency the
Pi measures; it can test a real Pi from any Linux machine.

Every push to `main` runs the tests (also on an emulated ARMv6 CPU), the
end-to-end latency test, builds all binaries and publishes a GitHub release
named after the CI run number. `releases/latest/download/<file>` always points
to the newest build. PC and Pi check that their protocol versions match and
say which side to update.

| Release file | For |
|---|---|
| `AudioRelay.exe` | Windows 10/11 x64 |
| `audiorelay-armv6` | Raspberry Pi 1, Zero (32-bit OS) |
| `audiorelay-armv7` | Raspberry Pi 2, 3, Zero 2 W (32-bit OS) |
| `audiorelay-aarch64` | Raspberry Pi 3, 4, 5, Zero 2 W (64-bit OS); ARM Synology NAS |
| `AudioRelay.apk` | Android 8.1+ phone (receiver instead of the Pi) |
| `AudioRelay.aar` | The same receiver as a library, for another Android app |
| `audiorelay-x86_64` | Intel/AMD Synology NAS; any 64-bit Linux PC (testing) |

### Repository layout

```
crates/core   protocol, auth, jitter buffer, clock sync, discovery, PC connection loop (shared)
crates/pi     Raspberry Pi server: raw ALSA, headset detection, service, install/update/status
crates/win    Windows app: WASAPI capture/playback, VB-Audio devices, local mode, tray UI
crates/android native part of the Android receiver: AAudio, JNI, engine simulator
android/      Android app (Java UI and service, manifest, test signing key)
scripts/      end-to-end latency test, NAS imitation test, APK build
```

---

# Tutorial: from a blank Raspberry Pi to sound in the headset

Follow the parts in order. Plan about 30 minutes on a Zero 2 W (an hour on a
Pi 1, which is slow on first boot).

## What you need

- The Raspberry Pi and its power supply (5 V, 2.5 A for a Zero 2 W; 2 A is
  plenty for a Pi 1 B+). This tutorial covers the **Raspberry Pi Zero 2 W**
  (built-in Wi-Fi) and the **Raspberry Pi 1 B+** (USB Wi-Fi key); steps that
  differ say so.
- A microSD card (the 8 GB one is fine) and a way to plug it into the PC
  (SD adapter or USB card reader).
- Pi 1 B+ only: the USB Wi-Fi key, plugged **directly** into the Pi.
- The headset's USB dongle, on its 1 m extension cable, plugged into the Pi.
  On a Zero 2 W: through a micro-USB OTG adapter in the port marked **USB**
  (the one next to the HDMI), not **PWR IN**.
- An Ethernet cable is handy for the first boot if the Wi-Fi key turns out not
  to work out of the box (optional).
- A Windows PC on the same home network.

## Part 1 — Write the system on the SD card (on Windows)

1. Download **Raspberry Pi Imager** from <https://www.raspberrypi.com/software/>
   ("Download for Windows"), install it and launch it.
2. Insert the microSD card into the PC.
3. **Device**: choose **Raspberry Pi Zero 2 W** (or **Raspberry Pi 1** for the
   B+), then **Next**.
4. **OS**: choose **Raspberry Pi OS (other)** → **Raspberry Pi OS Lite
   (64-bit)** on a Zero 2 W, **Raspberry Pi OS Lite (32-bit)** on a Pi 1 (the
   64-bit version does not run there). Lite = no desktop: lighter, and no
   PulseAudio/PipeWire. Then **Next**.
5. **Storage**: select the microSD card (double-check the size, it will be
   erased), then **Next**.
6. **Customisation** — fill every tab, it saves you plugging a screen:
   - **Hostname**: `audiorelay`
   - **Localisation**: capital city **Paris** (sets the time zone
     `Europe/Paris`, the French keyboard and the Wi-Fi country `FR`).
   - **User**: a user name and a password, for example `user` and a password
     of your choice. You will use them for SSH.
   - **Wi-Fi**: **secure network**, your network name (SSID) and its password.
     (Built-in Wi-Fi on the Zero 2 W; on a Pi 1 it applies to the USB key.
     Either way it is `wlan0`.)
   - **Remote access**: turn on **Enable SSH**. Choose **Use password
     authentication** (simplest) or **Use public key authentication** if you
     already have an SSH key on Windows (`C:\Users\<you>\.ssh\id_ed25519.pub`).
   - **Raspberry Pi Connect**: leave off.
7. **Writing**: check the summary, **Write**, then **I understand, erase and
   write**. Wait for the write and the verification, then **Finish** and eject
   the card.

## Part 2 — First boot

1. Put the microSD card in the Pi. Plug in the headset dongle (on its
   extension; OTG adapter on a Zero 2 W) and, on a Pi 1, the USB Wi-Fi key.
   Plug the power supply last.
2. Wait **3 minutes** (**5** on a Pi 1). The first boot is long: it expands the file
   system, applies your settings and connects to Wi-Fi (the green LED blinks
   while it works).
3. On Windows, open **Terminal** (or PowerShell) and connect:
   ```
   ssh user@audiorelay.local
   ```
   (replace `user` with the user name you chose). Type `yes` to accept the
   key fingerprint the first time, then your password.

   If `audiorelay.local` is not found:
   - wait two more minutes and try again;
   - or find the Pi's IP address in your router's device list (named
     `audiorelay`) and use `ssh user@<that address>`;
   - if the Pi never appears, the Wi-Fi key probably needs attention: plug an
     Ethernet cable between the Pi and the router, connect with SSH again
     (same command), and see "Wi-Fi key troubleshooting" below.

4. Optional but recommended, update the system (10 minutes on a Zero 2 W,
   20–40 on a Pi 1; you can also do it another day):
   ```
   sudo apt update && sudo apt full-upgrade -y && sudo reboot
   ```
   Reconnect with `ssh` after the reboot (about 2 minutes).

### Check the Wi-Fi key and the headset

```
ip -brief addr          # wlan0 should be UP with an address
iw dev wlan0 link       # Wi-Fi signal (dBm): above -65 dBm is good
aplay -l                # the headset should be listed as a USB card
arecord -l              # the headset microphone
```

For the Arctis 7, `aplay -l` shows one card with two devices (0 = Chat, mono;
1 = Game, stereo).

### Wi-Fi key troubleshooting

With the Pi on Ethernet:

```
lsusb                     # the key should appear here
nmcli device status       # is there a wifi device (wlan0)?
sudo nmcli radio wifi on
sudo nmcli device wifi list
sudo nmcli device wifi connect "<network name>" password "<Wi-Fi password>"
```

If `nmcli device status` shows no `wifi` device, the key's chip has no driver
in Raspberry Pi OS: keep the Pi on Ethernet (it is also the lowest-latency
option) or try another key. Once Wi-Fi works you can unplug the Ethernet cable;
AudioRelay works the same on Wi-Fi or Ethernet, nothing to configure.

## Part 3 — Install AudioRelay on the Pi

Still in the SSH session:

```
curl -L -o audiorelay https://github.com/KrustyLeBot/AudioRelay/releases/latest/download/audiorelay-aarch64
chmod +x audiorelay
sudo ./audiorelay install
```

That is the 64-bit build (Zero 2 W, Pi 3/4/5 with the 64-bit OS). On a Pi 1
(32-bit OS) download `audiorelay-armv6` instead; `uname -m` says which you
have (`aarch64` or `armv6l`).

`install` asks you to **choose the AudioRelay password** (typed twice). You
will type it once on each PC. Then it sets everything up and starts the
service. Check:

```
audiorelay status
```

You should see `Service : active` and your headset, for example
`Casque : SteelSeries Arctis 7 (Game + Chat séparés + micro)`.

The Pi side is done: it starts by itself at every boot, finds the headset when
it is plugged in, and announces itself on the network. You can close SSH
(`exit`).

## Part 4 — Windows (do it on each PC)

### 4.1 Install the virtual cables

AudioRelay needs one or two virtual cable drivers. You only install them;
AudioRelay finds them and sets Windows by itself.

1. **Virtual Audio Cable (VAC)** — the fast one (the sound reaches
   AudioRelay ~40 ms sooner than through VB-Cable). Download it from
   <https://vac.muzychenko.net/en/download.htm>, run the setup **as
   administrator**, restart the PC.
   - The **trial** works fully but a voice says "trial" every few seconds
     after 30 minutes; the paid licence removes it. To switch later:
     uninstall the trial, install the full version, restart, then
     AudioRelay → **Reconfigurer** (it also re-detects by itself).
   - Set **3 lines**: start menu → *Virtual Audio Cable Control Panel*
     (as administrator) → *Cables* = **3** → *Set*. Line 1 = Game, 2 = Chat,
     3 = microphone; AudioRelay picks them by itself. This works with the
     trial too. With 2 lines Chat is mixed into Game; with 1 line there is
     no virtual microphone unless VB-CABLE is installed.
2. **VB-CABLE** (free, optional: only to carry the microphone with 1 VAC
   line): <https://vb-audio.com/Cable/> → *VB-CABLE Driver Pack* →
   extract → right-click **VBCABLE_Setup_x64.exe** → **Run as
   administrator** → **Install Driver** → restart. Leave its *Latency* at
   the default.

Without VAC, AudioRelay still works with the VB-Audio cables (VB-CABLE A+B
or Hi-Fi Cable for Game/Chat), with ~10 ms more latency.

### 4.2 Install AudioRelay

1. Download **AudioRelay.exe** from
   <https://github.com/KrustyLeBot/AudioRelay/releases/latest/download/AudioRelay.exe>.
2. Put it in a folder of your own, for example `C:\Users\<you>\AudioRelay\`
   (not in *Downloads*, which you may clean up; the autostart points to this
   location).
3. Double-click it. Windows SmartScreen may say the app is unrecognised: **More
   info** → **Run anyway** (the exe is not code-signed).
4. If Windows Firewall asks, allow AudioRelay on **private networks** (it
   listens for the Pi's discovery beacon).
5. A window says Windows is set and shows the 4-line table (next step).
   Then AudioRelay asks for the **password** you chose on the Pi.
6. The icon near the clock turns **green**; hover it to see the latency
   (`AudioRelay : 9 ms`).

### 4.3 Devices

Nothing to choose in Windows: AudioRelay sets the default output, the
communication output and the inputs, and puts them back if Windows or an
installer changes them. The **Reconfigurer** button (statistics window or
tray menu) redoes everything and shows the short table, for example with
one VAC line:

| Where | Pick |
|---|---|
| Windows output | **Line 1** (set by AudioRelay) |
| Windows input | **CABLE Output** (set by AudioRelay) |
| Discord output | **Default** |
| Discord microphone | **Default** |

With 3 VAC lines, Discord output is **Line 2** (the table says so).

The Windows volume (keyboard wheel, mixer) changes the Game sound in the
headset; Chat keeps Discord's own volume and the headset's ChatMix. The
receiver (Pi or phone) keeps its own volume at 100 %.

### 4.4 Check

- Play something: you hear it in the headset.
- Right-click the icon → **Statistiques…**: live latency (average, min, max,
  99th percentile) with its breakdown, jitter, lost/late packets, ALSA
  underruns, Pi CPU, Wi-Fi signal and the detected headset.
- Talk in Discord's *Mic Test* (Voice & Video settings).

For the second PC, repeat part 4 (same password). Both can stay on: the Pi
mixes them.

## Part 5 (optional) — Android phone instead of the Pi

You need an OTG adapter for the dongle (USB-C male → USB-A female; one with a
charging port lets the phone charge while it plays).

1. On the phone, open
   <https://github.com/KrustyLeBot/AudioRelay/releases/latest/download/AudioRelay.apk>.
   Android asks to allow installing apps from the browser: allow it, then
   *Installer*. If Play Protect warns about an unknown app, choose *Plus de
   détails* → *Installer quand même* (it is signed with a test key, see
   [Signing](#signing)).
2. Open **AudioRelay**. Allow the **microphone** (for the headset mic) and
   **notifications**. Choose a password (the same as the Pi's is simplest).
3. Plug the dongle into the phone with the OTG adapter. The screen lists it
   under *USB*.
4. Tap **Démarrer**. Tap *Ne pas limiter en arrière-plan* once and accept, so
   Android does not stop the service.
5. On the PC nothing changes: AudioRelay finds the phone by itself. If the Pi
   is also on, the PC may pick it first: stop it while testing
   (`sudo systemctl stop audiorelay`, and `start` to come back). If the
   password differs, menu → *Mot de passe du récepteur…*.
6. The latency is shown on the phone and on the PC (statistics window), with
   the **Android/USB** part separated.

Tips: put the phone on 5 GHz Wi-Fi if the router has it (the dongle uses
2.4 GHz), and tick *Garder l'écran allumé* for the lowest latency: Android
only applies its low-latency Wi-Fi mode while the screen is on. New versions:
*Télécharger la dernière version* in the app, then install over the old one.

## Getting the lowest latency

- Look at the breakdown in the statistics window:
  - **Capture Windows** is the Windows mixer period. If it shows 10 ms, the
    cable driver does not offer the low-latency mode; nothing more to gain
    there.
  - **Réseau** and **Tampon de gigue** grow with Wi-Fi jitter. Ethernet on the
    Pi is the biggest win; otherwise keep the Pi's Wi-Fi key away from the
    headset dongle (both use 2.4 GHz) and close to the router.
  - **Sortie audio** (ALSA buffer on the Pi): set `alsa_periods = 2` in
    `/etc/audiorelay/audiorelay.conf` to save 1 ms if `audiorelay status`
    shows no underruns ("Coupures ALSA").
- `packet_us = 1000` saves about 1.5 ms but quadruples the packet rate; try it
  on Ethernet, and watch the Pi CPU in the statistics.
- After any change: `sudo systemctl restart audiorelay`.

## Troubleshooting

| Symptom | What to do |
|---|---|
| Icon stays orange "Recherche du récepteur (Pi ou Android)…" | Is the Pi on (`ssh user@audiorelay.local`, `audiorelay status`)? Some routers block discovery between Wi-Fi and Ethernet: add `server = <Pi IP address>` to `%APPDATA%\AudioRelay\config.ini` and restart AudioRelay |
| "Mot de passe refusé" | Menu → *Mot de passe du récepteur…*; on the Pi `sudo audiorelay password` sets a new one |
| "Mettez à jour AudioRelay sur le récepteur / sur ce PC" | Pi: `sudo audiorelay update`. PC: menu → *Rechercher une mise à jour* (or download the exe again) |
| No sound, icon green | *Reconfigurer* (statistics window); `audiorelay status` must show the headset; with VB-Cable, leave its *Latency* at the default (3x256 gives silence) |
| No sound from an app that worked before | Apps that render through the Windows low-latency API are not in the loopback; set `cable_capture = 1` in `config.ini` |
| Crackles | Check "Coupures sortie" and lost packets in the statistics; move the Wi-Fi key, try Ethernet, or set `alsa_periods = 3` / `jitter_min_us = 2000` |
| One headset output silent (Chat or Game) | *Redémarrer le récepteur* (PC menu or statistics window). If it comes back: check the ChatMix dial, then stop the service and run `audiorelay tone` as root: it beeps on Game, then on Chat, without any PC. Start the service again afterwards |
| Headset not detected | `audiorelay devices`; unplug/replug the dongle (hotplug is supported); see the profiles section |
| Logs | Pi: `journalctl -u audiorelay -f`. PC: menu → *Ouvrir le journal* |

## Licence

MIT.
