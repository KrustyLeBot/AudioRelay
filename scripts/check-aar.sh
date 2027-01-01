#!/usr/bin/env bash
# Builds a throwaway app around AudioRelay.aar with Gradle, as a host app would,
# and checks what ends up in it.
#
# Usage: scripts/check-aar.sh AudioRelay.aar   (needs ANDROID_HOME and gradle)
set -euo pipefail
AAR=$(realpath "$1")
SDK=${ANDROID_HOME:-${ANDROID_SDK_ROOT:?set ANDROID_HOME}}
W=$(mktemp -d)
trap 'rm -rf "$W"' EXIT
mkdir -p "$W/src/main/java/host"

cat > "$W/settings.gradle" <<'EOF'
pluginManagement { repositories { google(); mavenCentral() } }
dependencyResolutionManagement { repositories { google(); mavenCentral() } }
rootProject.name = 'host'
EOF
cat > "$W/build.gradle" <<EOF
plugins { id 'com.android.application' version '8.9.1' }
android {
    namespace 'host'
    compileSdk 35
    defaultConfig { applicationId 'host.app'; minSdk 31; targetSdk 35; versionCode 1; versionName '1' }
    compileOptions { sourceCompatibility JavaVersion.VERSION_17; targetCompatibility JavaVersion.VERSION_17 }
}
dependencies { implementation files('$AAR') }
EOF
echo '<manifest xmlns:android="http://schemas.android.com/apk/res/android"><application android:label="Host" /></manifest>' \
  > "$W/src/main/AndroidManifest.xml"
cat > "$W/src/main/java/host/Host.java" <<'EOF'
package host;

import android.content.Context;
import com.krustylebot.audiorelay.AudioRelay;

class Host {
    static String use(Context c) {
        AudioRelay.setEnabled(c, !AudioRelay.isEnabled(c));
        if (!AudioRelay.hasPassword(c) && !AudioRelay.isRunning()) AudioRelay.openScreen(c);
        return AudioRelay.status();
    }
}
EOF
gradle -p "$W" assembleDebug --console=plain -q

APK="$W/build/outputs/apk/debug/host-debug.apk"
BT=$(ls -d "$SDK"/build-tools/* | sort -V | tail -1)
"$BT/aapt2" dump badging "$APK" > "$W/badging"
"$BT/aapt2" dump xmltree --file AndroidManifest.xml "$APK" > "$W/manifest"
unzip -l "$APK" > "$W/files"

fail() { echo "::error::AudioRelay.aar: $1"; cat "$W/manifest"; exit 1; }
grep -q "RECORD_AUDIO" "$W/badging" || fail "the microphone permission is missing"
grep -q "com.krustylebot.audiorelay.RelayService" "$W/manifest" || fail "the service is missing"
grep -q "lib/arm64-v8a/libaudiorelay.so" "$W/files" || fail "the native library is missing"
! grep -q "launchable-activity" "$W/badging" || fail "it adds a launcher icon"
! grep -q "REQUEST_INSTALL_PACKAGES" "$W/badging" || fail "it asks to install packages"
# The headset trigger must be off until the host app turns it on.
grep -A8 "com.krustylebot.audiorelay.UsbActivity" "$W/manifest" | grep -q "enabled.*=false" \
  || grep -B8 "com.krustylebot.audiorelay.UsbActivity" "$W/manifest" | grep -q "enabled.*=false" \
  || fail "the headset trigger is on by default"
echo "AudioRelay.aar: OK in a host app"
