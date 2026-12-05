#!/usr/bin/env bash
set -euo pipefail

# SilkWarp v5 Multi-OS Native Build Helper (macOS / Android / HarmonyOS NEXT)
# Usage:
#   ./v5/scripts/build-unix-targets.sh macos
#   ./v5/scripts/build-unix-targets.sh android
#   ./v5/scripts/build-unix-targets.sh harmonyos

TARGET="${1:-macos}"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
V5_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"

cd "${V5_ROOT}"

case "${TARGET}" in
  macos)
    echo "[macOS] Building Universal libsw_ffi.a (arm64 + x86_64)..."
    cargo build --release -p sw-ffi --target aarch64-apple-darwin
    cargo build --release -p sw-ffi --target x86_64-apple-darwin
    mkdir -p target/universal-macos
    lipo -create \
      target/aarch64-apple-darwin/release/libsw_ffi.a \
      target/x86_64-apple-darwin/release/libsw_ffi.a \
      -output target/universal-macos/libsw_ffi.a
    echo "[macOS] Building SwiftPM native app (VideoToolbox + Metal + NSCursor)..."
    SW_FFI_LIB_DIR="${V5_ROOT}/target/universal-macos" swift build --package-path platforms/macos -c release
    echo "[OK] macOS binary: ${V5_ROOT}/platforms/macos/.build/release/SilkWarpMacApp"
    ;;

  android)
    echo "[Android] Building libsw_ffi.so for arm64-v8a & x86_64 via cargo-ndk..."
    cargo ndk -t arm64-v8a -t x86_64 \
      -o platforms/android/app/src/main/jniLibs \
      build --release -p sw-ffi
    echo "[OK] Android jniLibs ready under v5/platforms/android/app/src/main/jniLibs/"
    ;;

  harmonyos)
    echo "[HarmonyOS NEXT] Building libsw_ffi.so for aarch64-unknown-linux-ohos..."
    echo "Ensure OHOS_NDK_HOME points to DevEco Studio OpenHarmony NDK (API 12+)."
    cargo +nightly build -Z build-std --release -p sw-ffi --target aarch64-unknown-linux-ohos
    mkdir -p platforms/harmonyos/entry/libs/arm64-v8a
    cp target/aarch64-unknown-linux-ohos/release/libsw_ffi.so platforms/harmonyos/entry/libs/arm64-v8a/
    echo "[OK] HarmonyOS NEXT libsw_ffi.so staged under v5/platforms/harmonyos/entry/libs/arm64-v8a/"
    ;;

  *)
    echo "Usage: $0 [macos|android|harmonyos]" >&2
    exit 1
    ;;
esac
