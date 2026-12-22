#!/usr/bin/env bash
# Build the Android app into dist/Odins-Mirror-Android.apk. Runs in Git Bash on
# Windows, and on Linux and macOS. Needs the Android SDK (build-tools, a
# platform, the NDK), a JDK, CMake and Ninja or Make (Opus is C), and:
#   rustup target add aarch64-linux-android x86_64-linux-android
#
#   scripts/build-android.sh [abi...]     default: arm64-v8a (phones)
#                                         x86_64 is for the emulator
#
# Signed with ANDROID_KEYSTORE (+ ANDROID_KEYSTORE_PASSWORD), or else a
# throwaway key kept in target/android: fine for trying it, but Android only
# updates an app with one signed by the same key.
set -euo pipefail
cd "$(dirname "$0")/.."
SDK="${ANDROID_HOME:-${LOCALAPPDATA:-$HOME}/Android/Sdk}"
SDK="${SDK//\\//}"
[ -d "$SDK" ] || SDK="$HOME/Library/Android/sdk"
NDK="${ANDROID_NDK_HOME:-$(ls -d "$SDK"/ndk/* | sort -V | tail -1)}"
NDK="${NDK//\\//}"
TOOLS="$(ls -d "$SDK"/build-tools/* | sort -V | tail -1)"
PLATFORM="$(ls -d "$SDK"/platforms/android-* | sort -V | tail -1)/android.jar"
case "$(uname -s)" in
  Linux) host=linux-x86_64 exe= ;;
  Darwin) host=darwin-x86_64 exe= ;;
  *) host=windows-x86_64 exe=.exe ;;
esac
BIN="$NDK/toolchains/llvm/prebuilt/$host/bin"
API=26
# Opus is built with CMake, which on Windows needs the SDK's Ninja.
export ANDROID_NDK_HOME="$NDK" ANDROID_PLATFORM="android-$API"
if ! command -v ninja >/dev/null; then
  cmake_bin="$(ls -d "$SDK"/cmake/*/bin 2>/dev/null | sort -V | tail -1 || true)"
  [ "$host" != windows-x86_64 ] || cmake_bin="$(cygpath "$cmake_bin")"
  [ -z "$cmake_bin" ] || export PATH="$PATH:$cmake_bin"
fi
APP=apps/odins-mirror-android
OUT=target/android
VERSION="$(sed -n 's/^version *= *"\(.*\)"/\1/p' Cargo.toml | head -1)"
IFS=. read -r a b c <<<"$VERSION"
CODE=$((a * 10000 + b * 100 + c))

rm -rf "$OUT/apk" "$OUT/classes"
mkdir -p "$OUT/apk/lib" "$OUT/classes" dist
JAVA_BIN="${JAVA_HOME:+${JAVA_HOME//\\//}/bin/}"

# The little that Android only lets Java do (capturing the screen, touching for
# viewers). First, because it's quick to fail.
"${JAVA_BIN}javac" -nowarn -Xlint:-options --release 11 -classpath "$PLATFORM" -d "$OUT/classes" $(find "$APP/java" -name '*.java')
java -cp "$TOOLS/lib/d8.jar" com.android.tools.r8.D8 --release --min-api "$API" --lib "$PLATFORM" --output "$OUT/apk" \
  $(find "$OUT/classes" -name '*.class')
for abi in "${@:-arm64-v8a}"; do
  case "$abi" in
    arm64-v8a) triple=aarch64-linux-android ;;
    x86_64) triple=x86_64-linux-android ;;
    *) echo "unknown ABI $abi" >&2; exit 1 ;;
  esac
  up="$(tr 'a-z-' 'A-Z_' <<<"$triple")"
  # clang itself rather than the NDK's .cmd wrappers, which break on spaces.
  env "CC_${triple//-/_}=$BIN/clang$exe" "AR_${triple//-/_}=$BIN/llvm-ar$exe" \
    "CFLAGS_${triple//-/_}=--target=$triple$API" \
    "CARGO_TARGET_${up}_LINKER=$BIN/clang$exe" \
    "CARGO_TARGET_${up}_RUSTFLAGS=-Clink-arg=--target=$triple$API -Clink-arg=-Wl,-z,max-page-size=16384" \
    cargo build --release --lib -p odins-mirror-android --target "$triple"
  mkdir -p "$OUT/apk/lib/$abi"
  cp "target/$triple/release/libodins_mirror_android.so" "$OUT/apk/lib/$abi/"
  "$BIN/llvm-strip$exe" "$OUT/apk/lib/$abi/libodins_mirror_android.so"
done

"$TOOLS/aapt2$exe" compile --dir "$APP/res" -o "$OUT/res.zip"
"$TOOLS/aapt2$exe" link -o "$OUT/unsigned.apk" -I "$PLATFORM" --manifest "$APP/AndroidManifest.xml" \
  --min-sdk-version "$API" --target-sdk-version 34 --version-code "$CODE" --version-name "$VERSION" "$OUT/res.zip"
"${JAVA_BIN}jar" --update --file "$OUT/unsigned.apk" -C "$OUT/apk" lib -C "$OUT/apk" classes.dex
"$TOOLS/zipalign$exe" -f -P 16 4 "$OUT/unsigned.apk" "$OUT/aligned.apk"

KEYSTORE="${ANDROID_KEYSTORE:-$OUT/debug.keystore}"
export ANDROID_KEYSTORE_PASSWORD="${ANDROID_KEYSTORE_PASSWORD:-android}"
if [ ! -f "$KEYSTORE" ]; then
  "${JAVA_BIN}keytool" -genkeypair -keystore "$KEYSTORE" -storepass "$ANDROID_KEYSTORE_PASSWORD" \
    -alias odins-mirror -keyalg RSA -keysize 3072 -validity 10000 -dname "CN=Odin's Mirror test build" 2>/dev/null
fi
java -jar "$TOOLS/lib/apksigner.jar" sign --ks "$KEYSTORE" --ks-pass env:ANDROID_KEYSTORE_PASSWORD \
  --out dist/Odins-Mirror-Android.apk "$OUT/aligned.apk"
rm -f dist/Odins-Mirror-Android.apk.idsig
echo "dist/Odins-Mirror-Android.apk ($VERSION, ${*:-arm64-v8a})"
