#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "${ROOT_DIR}"

ARCH="$(uname -m)"
APP_NAME="Duckling"
BIN_NAME="duckling"
APP_ID="io.github.carloaugx.duckling"
APPDIR="${ROOT_DIR}/AppDir"
OUT_APPIMAGE="${ROOT_DIR}/${APP_NAME}-${ARCH}.AppImage"

if [ "${SKIP_CARGO_BUILD:-0}" != "1" ]; then
  echo "==> [1/3] Building optimized Rust release binary (--release)..."
  cargo build --release --offline
fi

echo "==> [2/3] Preparing AppDir structure..."
rm -rf "${APPDIR}"
mkdir -p "${APPDIR}/usr/bin"
mkdir -p "${APPDIR}/usr/share/applications"
mkdir -p "${APPDIR}/usr/share/metainfo"
mkdir -p "${APPDIR}/usr/share/icons/hicolor/scalable/apps"
mkdir -p "${APPDIR}/usr/share/icons/hicolor/256x256/apps"

cp "target/release/${BIN_NAME}" "${APPDIR}/usr/bin/${BIN_NAME}"
chmod +x "${APPDIR}/usr/bin/${BIN_NAME}"

cp "packaging/AppRun" "${APPDIR}/AppRun"
chmod +x "${APPDIR}/AppRun"

cp "packaging/${APP_ID}.desktop" "${APPDIR}/${APP_ID}.desktop"
cp "packaging/${APP_ID}.desktop" "${APPDIR}/usr/share/applications/${APP_ID}.desktop"
cp "packaging/${APP_ID}.metainfo.xml" "${APPDIR}/usr/share/metainfo/${APP_ID}.metainfo.xml"

cp "assets/duckling.svg" "${APPDIR}/usr/share/icons/hicolor/scalable/apps/${APP_ID}.svg"

if command -v rsvg-convert >/dev/null 2>&1; then
  rsvg-convert -w 256 -h 256 "assets/duckling.svg" -o "${APPDIR}/${APP_ID}.png"
  cp "${APPDIR}/${APP_ID}.png" "${APPDIR}/usr/share/icons/hicolor/256x256/apps/${APP_ID}.png"
else
  cp "assets/duckling.svg" "${APPDIR}/${APP_ID}.svg"
fi

if [ "${PREPARE_ONLY:-0}" = "1" ]; then
  echo "AppDir prepared at ${APPDIR}"
  exit 0
fi

echo "==> [3/3] Packaging AppImage..."
if ! command -v appimagetool >/dev/null 2>&1; then
  echo "Error: 'appimagetool' not found in PATH." >&2
  exit 1
fi

APPIMAGETOOL_BIN="$(command -v appimagetool)"
RUNTIME_FILE="${ROOT_DIR}/packaging/runtime-${ARCH}"
if [ ! -f "${RUNTIME_FILE}" ]; then
  OFFSET="$("${APPIMAGETOOL_BIN}" --appimage-offset 2>/dev/null || true)"
  if [ -n "${OFFSET}" ] && [ "${OFFSET}" -gt 0 ] 2>/dev/null; then
    head -c "${OFFSET}" "${APPIMAGETOOL_BIN}" > "${RUNTIME_FILE}"
    chmod +x "${RUNTIME_FILE}"
  fi
fi

RUNTIME_ARGS=()
if [ -f "${RUNTIME_FILE}" ]; then
  RUNTIME_ARGS=(--runtime-file "${RUNTIME_FILE}")
fi

if command -v appstreamcli >/dev/null 2>&1; then
  appstreamcli validate --no-net "${APPDIR}/usr/share/metainfo/${APP_ID}.metainfo.xml"
fi

ARCH="${ARCH}" APPIMAGE_EXTRACT_AND_RUN=1 "${APPIMAGETOOL_BIN}" --no-appstream "${RUNTIME_ARGS[@]}" "${APPDIR}" "${OUT_APPIMAGE}"
chmod +x "${OUT_APPIMAGE}"

echo ""
echo "AppImage built successfully:"
ls -lh "${OUT_APPIMAGE}"
