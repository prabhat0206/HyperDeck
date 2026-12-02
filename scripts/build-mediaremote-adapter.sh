#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
SRC_DIR="$ROOT/third_party/mediaremote-adapter"
OUT_DIR="${1:-$ROOT/target/mediaremote}"
BUILD_DIR="${HYPERDECK_MRA_BUILD_DIR:-${DESKBOX_MRA_BUILD_DIR:-$ROOT/target/mediaremote-build}}"
ARCHS="${HYPERDECK_MRA_ARCHS:-${DESKBOX_MRA_ARCHS:-arm64;x86_64}}"

if [ ! -d "$SRC_DIR/src" ] || [ ! -f "$SRC_DIR/bin/mediaremote-adapter.pl" ]; then
  echo "error: vendored mediaremote-adapter missing at $SRC_DIR" >&2
  exit 1
fi

CLANG_BIN="/usr/bin/clang"
if [ ! -x "$CLANG_BIN" ]; then
  CLANG_BIN="$(xcrun --find clang 2>/dev/null || command -v clang)"
fi
CLANGXX_BIN="/usr/bin/clang++"
if [ ! -x "$CLANGXX_BIN" ]; then
  CLANGXX_BIN="$(xcrun --find clang++ 2>/dev/null || command -v clang++)"
fi

rm -rf "$OUT_DIR"
mkdir -p "$OUT_DIR"

if command -v cmake >/dev/null 2>&1; then
  rm -rf "$BUILD_DIR"
  mkdir -p "$BUILD_DIR"
  CC="$CLANG_BIN" CXX="$CLANGXX_BIN" cmake \
    -S "$SRC_DIR" \
    -B "$BUILD_DIR" \
    -DCMAKE_BUILD_TYPE=Release \
    -DCMAKE_OSX_ARCHITECTURES="$ARCHS" \
    >/dev/null
  cmake --build "$BUILD_DIR" --parallel >/dev/null
  cp -R "$BUILD_DIR/MediaRemoteAdapter.framework" "$OUT_DIR/MediaRemoteAdapter.framework"
  if [ -x "$BUILD_DIR/MediaRemoteAdapterTestClient" ]; then
    install -m 755 "$BUILD_DIR/MediaRemoteAdapterTestClient" "$OUT_DIR/MediaRemoteAdapterTestClient"
  fi
else
  # Direct Xcode CLT fallback when CMake is not installed.
  ARCH_FLAGS=()
  IFS=';' read -r -a arch_arr <<<"$ARCHS"
  for arch in "${arch_arr[@]}"; do
    [ -n "$arch" ] && ARCH_FLAGS+=(-arch "$arch")
  done

  FW_DIR="$OUT_DIR/MediaRemoteAdapter.framework"
  VER_DIR="$FW_DIR/Versions/A"
  mkdir -p "$VER_DIR/Headers" "$VER_DIR/Resources"

  ADAPTER_SOURCES=(
    "$SRC_DIR/src/adapter/env.m"
    "$SRC_DIR/src/adapter/get.m"
    "$SRC_DIR/src/adapter/globals.m"
    "$SRC_DIR/src/adapter/keys.m"
    "$SRC_DIR/src/adapter/now_playing.m"
    "$SRC_DIR/src/adapter/repeat.m"
    "$SRC_DIR/src/adapter/seek.m"
    "$SRC_DIR/src/adapter/send.m"
    "$SRC_DIR/src/adapter/shuffle.m"
    "$SRC_DIR/src/adapter/speed.m"
    "$SRC_DIR/src/adapter/stream.m"
    "$SRC_DIR/src/adapter/commands.m"
    "$SRC_DIR/src/adapter/test.m"
    "$SRC_DIR/src/private/MediaRemote.m"
    "$SRC_DIR/src/utility/Debounce.m"
    "$SRC_DIR/src/utility/helpers.m"
  )

  "$CLANG_BIN" \
    "${ARCH_FLAGS[@]}" \
    -dynamiclib \
    -fobjc-arc \
    -fvisibility=default \
    -O2 \
    -I"$SRC_DIR/include" \
    -I"$SRC_DIR/src" \
    -install_name "@rpath/MediaRemoteAdapter.framework/Versions/A/MediaRemoteAdapter" \
    -framework Foundation \
    -framework AppKit \
    -framework UniformTypeIdentifiers \
    -o "$VER_DIR/MediaRemoteAdapter" \
    "${ADAPTER_SOURCES[@]}"

  cp "$SRC_DIR/include/MediaRemoteAdapter.h" "$VER_DIR/Headers/MediaRemoteAdapter.h"
  cat >"$VER_DIR/Resources/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleDevelopmentRegion</key>
  <string>en</string>
  <key>CFBundleExecutable</key>
  <string>MediaRemoteAdapter</string>
  <key>CFBundleIdentifier</key>
  <string>com.vandenbe.MediaRemoteAdapter</string>
  <key>CFBundleInfoDictionaryVersion</key>
  <string>6.0</string>
  <key>CFBundleName</key>
  <string>MediaRemoteAdapter</string>
  <key>CFBundlePackageType</key>
  <string>FMWK</string>
  <key>CFBundleShortVersionString</key>
  <string>0.1</string>
  <key>CFBundleVersion</key>
  <string>0.1.0</string>
</dict>
</plist>
PLIST

  ln -sfn A "$FW_DIR/Versions/Current"
  ln -sfn Versions/Current/MediaRemoteAdapter "$FW_DIR/MediaRemoteAdapter"
  ln -sfn Versions/Current/Headers "$FW_DIR/Headers"
  ln -sfn Versions/Current/Resources "$FW_DIR/Resources"
  codesign --force --deep --sign - "$FW_DIR" >/dev/null

  "$CLANG_BIN" \
    "${ARCH_FLAGS[@]}" \
    -fobjc-arc \
    -O2 \
    -I"$SRC_DIR/src/test" \
    -framework Foundation \
    -framework MediaPlayer \
    -o "$OUT_DIR/MediaRemoteAdapterTestClient" \
    "$SRC_DIR/src/test/main.m" \
    "$SRC_DIR/src/test/NowPlayingTest.m"
fi

install -m 755 "$SRC_DIR/bin/mediaremote-adapter.pl" "$OUT_DIR/mediaremote-adapter.pl"
