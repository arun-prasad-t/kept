#!/usr/bin/env bash
# Build the ARM64 Android APK (and optionally AAB with --bundle).
# The Rust program is packed as libkept.so with 16 KB ELF page alignment.
set -euo pipefail

BUILD_BUNDLE=0
for arg in "$@"; do
  case "$arg" in
    --bundle) BUILD_BUNDLE=1 ;;
    *) echo "Unknown option: $arg" >&2; exit 2 ;;
  esac
done

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
export ANDROID_HOME="${ANDROID_HOME:-${ANDROID_SDK_ROOT:-$HOME/android-sdk}}"
export ANDROID_SDK_ROOT="$ANDROID_HOME"
SDKMANAGER="$ANDROID_HOME/cmdline-tools/latest/bin/sdkmanager"
NDK_VERSION="27.2.12479018"

if [[ ! -x "$SDKMANAGER" ]]; then
  mkdir -p "$ANDROID_HOME/cmdline-tools"
  tmp="$(mktemp)"
  curl -fsSL -o "$tmp" https://dl.google.com/android/repository/commandlinetools-linux-11076708_latest.zip
  unzip -q "$tmp" -d "$ANDROID_HOME/cmdline-tools"
  mv "$ANDROID_HOME/cmdline-tools/cmdline-tools" "$ANDROID_HOME/cmdline-tools/latest"
  rm -f "$tmp"
fi

if [[ ! -d "$ANDROID_HOME/ndk/${NDK_VERSION}" ]] || [[ ! -d "$ANDROID_HOME/platforms/android-35" ]] || [[ ! -d "$ANDROID_HOME/build-tools/35.0.0" ]]; then
  timeout 120 yes | "$SDKMANAGER" --sdk_root="$ANDROID_HOME" --licenses >/dev/null || true
  "$SDKMANAGER" --sdk_root="$ANDROID_HOME" --install \
    "platforms;android-35" \
    "build-tools;35.0.0" \
    "ndk;${NDK_VERSION}"
fi

NDK="$ANDROID_HOME/ndk/${NDK_VERSION}"
HOST="$(uname -s | tr '[:upper:]' '[:lower:]')-x86_64"
CLANG="$NDK/toolchains/llvm/prebuilt/${HOST}/bin/aarch64-linux-android26-clang"
READELF="$NDK/toolchains/llvm/prebuilt/${HOST}/bin/llvm-readelf"
if [[ ! -x "$CLANG" ]]; then
  echo "missing Android linker: $CLANG" >&2
  exit 1
fi

rustup target add aarch64-linux-android
export CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER="$CLANG"
# 16 KB pages, required for Android 15/16 and Google Play.
export CARGO_TARGET_AARCH64_LINUX_ANDROID_RUSTFLAGS="-C link-arg=-Wl,-z,max-page-size=16384"
export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-2}"

cd "$ROOT"
cargo build --release --target aarch64-linux-android

ABI_DIR="$ROOT/android/app/src/main/jniLibs/arm64-v8a"
mkdir -p "$ABI_DIR"
cp -f "$ROOT/target/aarch64-linux-android/release/kept" "$ABI_DIR/libkept.so"
"$NDK/toolchains/llvm/prebuilt/${HOST}/bin/llvm-strip" --strip-unneeded "$ABI_DIR/libkept.so"
chmod 755 "$ABI_DIR/libkept.so"

# Verify 16 KB ELF LOAD alignment.
if [[ -x "$READELF" ]]; then
  if ! "$READELF" -l "$ABI_DIR/libkept.so" | awk '/LOAD/{p=1} p && /0x4000|0x10000/{ok=1} END{exit !ok}'; then
    echo "warning: could not confirm 16 KB alignment in libkept.so" >&2
  else
    echo "verified: libkept.so has >= 16 KB ELF LOAD alignment"
  fi
fi

name="$(sed -n 's/^version = "\([^"]*\)"/\1/p' "$ROOT/Cargo.toml" | head -1)"
if [[ ! "$name" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
  echo "Cargo.toml version must look like 0.2.0, not ${name}" >&2
  exit 1
fi
IFS=. read -r major minor patch <<<"$name"
code=$((10#$major * 10000 + 10#$minor * 100 + 10#$patch))

printf 'sdk.dir=%s\n' "$ANDROID_HOME" > "$ROOT/android/local.properties"
chmod +x "$ROOT/android/gradlew"

GRADLE_TASKS=("assembleRelease")
if [[ "$BUILD_BUNDLE" -eq 1 ]]; then
  GRADLE_TASKS+=("bundleRelease")
fi

(
  cd "$ROOT/android"
  ./gradlew --no-daemon "${GRADLE_TASKS[@]}" \
    -PkeptVersionName="$name" \
    -PkeptVersionCode="$code"
)

apk="$ROOT/android/app/build/outputs/apk/release/app-release.apk"
if [[ ! -f "$apk" ]]; then
  echo "release apk was not produced" >&2
  exit 1
fi
mkdir -p "$ROOT/outputs"
cp -f "$apk" "$ROOT/outputs/kept-android-arm64.apk"
python3 - "$ROOT/outputs/kept-android-arm64.apk" << 'PY'
import sys, zipfile
apk = sys.argv[1]
with zipfile.ZipFile(apk) as archive:
    names = archive.namelist()
if "lib/arm64-v8a/libkept.so" not in names:
    raise SystemExit("apk is missing libkept.so")
PY
echo "apk: $ROOT/outputs/kept-android-arm64.apk (Kept ${name}, versionCode ${code})"

if [[ "$BUILD_BUNDLE" -eq 1 ]]; then
  aab="$ROOT/android/app/build/outputs/bundle/release/app-release.aab"
  if [[ -f "$aab" ]]; then
    cp -f "$aab" "$ROOT/outputs/kept-android-arm64.aab"
    echo "aab: $ROOT/outputs/kept-android-arm64.aab"
  fi
fi
