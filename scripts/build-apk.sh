#!/usr/bin/env bash
# Builds AudioRelay.apk, and AudioRelay.aar (the same receiver as a library for
# another app) from the same classes and native code, without Gradle, with the Android SDK command-line
# tools (aapt2, d8, zipalign, apksigner) and the NDK (as preinstalled on
# GitHub's ubuntu runners).
#
# Usage: scripts/build-apk.sh [output.apk [output.aar]]
# Env:   ANDROID_HOME (or ANDROID_SDK_ROOT), ANDROID_NDK_HOME (or
#        ANDROID_NDK_LATEST_HOME), AUDIORELAY_BUILD (version code, default 1).
#
# The APK is signed with android/audiorelay-test.keystore, a test key
# committed on purpose so every build can update the previous one in place.
set -euo pipefail
cd "$(dirname "$0")/.."
OUT_APK=${1:-AudioRelay.apk}
OUT_AAR=$(realpath -m "${2:-AudioRelay.aar}")
SDK=${ANDROID_HOME:-${ANDROID_SDK_ROOT:?set ANDROID_HOME}}
NDK=${ANDROID_NDK_HOME:-${ANDROID_NDK_LATEST_HOME:?set ANDROID_NDK_HOME}}
BUILD=${AUDIORELAY_BUILD:-1}
MIN_API=27
TARGET_API=34
BT=$(ls -d "$SDK"/build-tools/* | sort -V | tail -1)
JAR="$SDK/platforms/android-$TARGET_API/android.jar"
[ -f "$JAR" ] || JAR=$(ls -d "$SDK"/platforms/android-*/android.jar | sort -V | tail -1)
echo "build-tools: $BT"
echo "platform:    $JAR"
echo "ndk:         $NDK"

# 1. Native library for each ABI.
TC="$NDK/toolchains/llvm/prebuilt/linux-x86_64/bin"
export CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER="$TC/aarch64-linux-android$MIN_API-clang"
export CARGO_TARGET_ARMV7_LINUX_ANDROIDEABI_LINKER="$TC/armv7a-linux-androideabi$MIN_API-clang"
cargo build --release -p audiorelay-android --lib \
  --target aarch64-linux-android --target armv7-linux-androideabi

W=target/apk
rm -rf "$W"
mkdir -p "$W/classes" "$W/dex" "$W/stage/lib/arm64-v8a" "$W/stage/lib/armeabi-v7a"
cp target/aarch64-linux-android/release/libaudiorelay.so "$W/stage/lib/arm64-v8a/"
cp target/armv7-linux-androideabi/release/libaudiorelay.so "$W/stage/lib/armeabi-v7a/"

# 2. Resources and manifest.
"$BT/aapt2" compile --dir android/res -o "$W/res.zip"
"$BT/aapt2" link -o "$W/base.apk" -I "$JAR" --manifest android/AndroidManifest.xml \
  --min-sdk-version $MIN_API --target-sdk-version $TARGET_API \
  --version-code "$BUILD" --version-name "build $BUILD" "$W/res.zip"

# 3. Java → dex.
javac --release 8 -Xlint:-options -cp "$JAR" -d "$W/classes" $(find android/src -name '*.java')
"$BT/d8" --release --min-api $MIN_API --lib "$JAR" --output "$W/dex" $(find "$W/classes" -name '*.class')
cp "$W/dex/classes.dex" "$W/stage/"

# 4. Assemble, align, sign.
cp "$W/base.apk" "$W/unsigned.apk"
(cd "$W/stage" && zip -q -r ../unsigned.apk classes.dex lib)
"$BT/zipalign" -p -f 4 "$W/unsigned.apk" "$W/aligned.apk"
"$BT/apksigner" sign --ks android/audiorelay-test.keystore --ks-pass pass:audiorelay \
  --key-pass pass:audiorelay --ks-key-alias audiorelay --out "$OUT_APK" "$W/aligned.apk"
"$BT/apksigner" verify --print-certs "$OUT_APK" | head -3
ls -l "$OUT_APK"

# 5. The library: no launcher icon, no self-update, no signature.
L="$W/aar"
mkdir -p "$L/res/drawable" "$L/res/xml" "$L/jni"
python3 scripts/library-manifest.py android/AndroidManifest.xml "$L/AndroidManifest.xml"
cp android/res/drawable/ic_stat.xml "$L/res/drawable/"
cp android/res/xml/usb_audio.xml "$L/res/xml/"
cp -r "$W"/stage/lib/* "$L/jni/"
echo '-keep class com.krustylebot.audiorelay.** { *; }' > "$L/proguard.txt"
"$BT/aapt2" compile --dir "$L/res" -o "$W/aar-res.zip"
# Also checks that the derived manifest is valid.
"$BT/aapt2" link -o "$W/aar-check.apk" -I "$JAR" --manifest "$L/AndroidManifest.xml" \
  --min-sdk-version $MIN_API --target-sdk-version $TARGET_API --output-text-symbols "$L/R.txt" "$W/aar-res.zip"
(cd "$W/classes" && zip -q -r ../aar/classes.jar .)
rm -f "$OUT_AAR"
(cd "$L" && zip -q -r "$OUT_AAR" .)
ls -l "$OUT_AAR"

# What the Android part is made of: unchanged hash = nothing new for the host app.
{
  echo "build=$BUILD"
  echo "android=$(git rev-parse HEAD:android HEAD:crates/android HEAD:crates/core HEAD:Cargo.lock HEAD:scripts/build-apk.sh HEAD:scripts/library-manifest.py | sha256sum | cut -c1-16)"
} > "${OUT_AAR%.aar}-aar.txt"
cat "${OUT_AAR%.aar}-aar.txt"
