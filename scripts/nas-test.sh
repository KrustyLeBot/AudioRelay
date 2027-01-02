#!/usr/bin/env bash
# Installs, runs and removes AudioRelay on an imitation of a Synology NAS:
# a throw-away overlay of this machine's file system with the DSM marker
# file, fake driver files, and stand-ins for insmod and systemctl.
# It does not test real drivers, DSM's systemd or a real dongle.
#
# Usage (as root): scripts/nas-test.sh path/to/static/audiorelay
set -euo pipefail
BIN=$(realpath "$1")
if [ "${NAS_TEST_INNER:-}" != 1 ]; then
  exec env NAS_TEST_INNER=1 unshare --mount --pid --fork --mount-proc "$(realpath "$0")" "$BIN"
fi
W=$(mktemp -d)
mount -t tmpfs tmpfs "$W"
mkdir -p "$W/up" "$W/work" "$W/root"
mount -t overlay overlay -o "lowerdir=/,upperdir=$W/up,workdir=$W/work" "$W/root"
R="$W/root"
mount -t proc proc "$R/proc"
mount -t tmpfs tmpfs "$R/run"
mount -t tmpfs -o mode=755 tmpfs "$R/dev"
mount -t tmpfs tmpfs "$R/usr/local"
mount -t tmpfs tmpfs "$R/tmp"
mknod -m 666 "$R/dev/null" c 1 3
mknod -m 666 "$R/dev/urandom" c 1 9
mkdir -p "$R/dev/snd" "$R/etc.defaults" "$R/lib/modules" "$R/etc/systemd/system"
touch "$R/etc.defaults/synoinfo.conf"
for m in snd snd-timer snd-pcm snd-hwdep snd-seq-device snd-rawmidi snd-usbmidi-lib snd-usb-audio; do touch "$R/lib/modules/$m.ko"; done
mkdir -p "$R/tmp/log"
printf '#!/bin/sh\necho "$1" >> /tmp/log/insmod\n' > "$R/tmp/insmod"
printf '#!/bin/sh\necho "$*" >> /tmp/log/systemctl\n' > "$R/tmp/systemctl"
chmod 755 "$R/tmp/insmod" "$R/tmp/systemctl"
SBIN=$(realpath /sbin); BINDIR=$(realpath /bin)
rm -f "$R$SBIN/insmod" "$R$BINDIR/systemctl"
cp "$R/tmp/insmod" "$R$SBIN/insmod"; cp "$R/tmp/systemctl" "$R$BINDIR/systemctl"
for n in controlC0 pcmC0D0c pcmC0D0p pcmC0D1p timer; do touch "$R/dev/snd/$n"; chmod 600 "$R/dev/snd/$n"; done
cp "$BIN" "$R/tmp/audiorelay"
fail() { echo "FAIL: $1"; cat "$W/log" 2>/dev/null || true; exit 1; }
AR=/usr/local/bin/audiorelay
before=$(cd "$W/up" && find . -type f -o -type l | sort)

# A strict umask must not lock the service out of its own files.
(umask 077; AUDIORELAY_PASSWORD=ci-secret chroot "$R" /tmp/audiorelay install)
grep -q "^enable audiorelay$" "$R/tmp/log/systemctl" || fail "service not enabled"
[ "$(head -1 "$R/tmp/log/insmod")" = /lib/modules/snd.ko ] && [ "$(wc -l < "$R/tmp/log/insmod")" = 8 ] || fail "drivers"
[ "$(stat -c '%u %a' "$R/usr/local/etc/audiorelay/audiorelay.conf")" = "47800 600" ] || fail "configuration file rights"

chroot "$R" $AR nas-run --null-audio > "$W/log" 2>&1 &
sleep 2
PARENT=$(pgrep -f "^$AR nas-run") || fail "service not running"
CHILD=$(pgrep -P "$PARENT") || fail "no audio process"
grep -q "^Uid:.47800.47800.47800.47800" "/proc/$CHILD/status" || fail "the service is not unprivileged"
grep -q "^CapEff:.0000000000000000" "/proc/$CHILD/status" || fail "the service has capabilities"
grep -q "^Groups:[[:space:]]*$" "/proc/$CHILD/status" || fail "the service kept extra groups"
[ "$(stat -c '%g %a' "$R/dev/snd/pcmC0D1p")" = "47800 660" ] || fail "sound device rights"
[ "$(stat -c '%g' "$R/dev/snd/timer")" = 0 ] || fail "timer should be left alone"
# Dongle unplugged, then plugged again.
rm "$R/dev/snd/pcmC0D1p"; sleep 1; touch "$R/dev/snd/pcmC0D1p"; sleep 1
[ "$(stat -c '%g' "$R/dev/snd/pcmC0D1p")" = 47800 ] || fail "hotplug"
grep "^Note" "$W/log" && echo "(limits of this machine, see above)"
OUT=$("$BIN" fakepc --server 127.0.0.1:47800 --password ci-secret --seconds 3 --quiet)
echo "$OUT" | grep -q "ok=true" || fail "no sound went through: $OUT"
kill -9 "$PARENT"; sleep 0.5
kill -0 "$CHILD" 2>/dev/null && fail "the service outlived its parent"
cat "$W/log"

# Restart asked by the PC: both processes end, systemd does the rest.
chroot "$R" $AR nas-run --null-audio > "$W/log" 2>&1 &
sleep 2
"$BIN" fakepc --server 127.0.0.1:47800 --password ci-secret --seconds 5 --restart --quiet > "$R/tmp/restart" || true
grep -q "^RESTART Accepted" "$R/tmp/restart" || fail "restart not accepted"
pgrep -f "^$AR" > /dev/null && fail "the service did not stop for a restart"

chroot "$R" $AR uninstall
after=$(cd "$W/up" && find . -type f -o -type l | sort)
[ "$before" = "$after" ] || fail "files left behind: $(diff <(echo "$before") <(echo "$after"))"
[ -z "$(find "$R/usr/local" -type f)" ] || fail "files left in /usr/local"
echo "NAS imitation: OK"
