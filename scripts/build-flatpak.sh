#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "${ROOT_DIR}"

APP_ID="io.github.carloaugx.duckling"
ARCH="$(uname -m)"
MANIFEST="${ROOT_DIR}/packaging/flatpak/${APP_ID}.local.yml"
BUILD_DIR="${ROOT_DIR}/flatpak-build"
REPO_DIR="${ROOT_DIR}/flatpak-repo"
BUNDLE_OUT="${ROOT_DIR}/Duckling-${ARCH}.flatpak"

echo "==> [1/4] Generating offline cargo-sources.json from Cargo.lock..."
python3 "${ROOT_DIR}/scripts/generate-cargo-sources.py"

if command -v appstreamcli >/dev/null 2>&1; then
  echo "==> [2/4] Validating AppStream metainfo (pedantic)..."
  appstreamcli validate --pedantic --no-net "${ROOT_DIR}/packaging/${APP_ID}.metainfo.xml"
fi

BUILDER_CMD=()
if command -v flatpak-builder >/dev/null 2>&1; then
  BUILDER_CMD=(flatpak-builder)
elif flatpak info org.flatpak.Builder >/dev/null 2>&1; then
  BUILDER_CMD=(flatpak run org.flatpak.Builder)
else
  echo "Error: neither 'flatpak-builder' nor 'org.flatpak.Builder' is installed." >&2
  echo "Install with:" >&2
  echo "  flatpak install --user flathub org.flatpak.Builder org.gnome.Sdk//51 org.freedesktop.Sdk.Extension.rust-stable//26.08" >&2
  exit 1
fi

echo "==> [3/4] Building Flatpak with ${BUILDER_CMD[*]}..."
"${BUILDER_CMD[@]}" \
  --force-clean \
  --user \
  --install-deps-from=flathub \
  --repo="${REPO_DIR}" \
  "${BUILD_DIR}" \
  "${MANIFEST}"

echo "==> [4/4] Exporting standalone Flatpak bundle..."
flatpak build-bundle "${REPO_DIR}" "${BUNDLE_OUT}" "${APP_ID}"

if flatpak info org.flatpak.Builder >/dev/null 2>&1; then
  echo "==> Running flatpak-builder-lint (Flathub checks)..."
  flatpak run --command=flatpak-builder-lint org.flatpak.Builder repo "${REPO_DIR}" || true
fi

if [ "${INSTALL_LOCAL:-0}" = "1" ]; then
  echo "==> Installing ${APP_ID} for current user..."
  flatpak install --user -y --reinstall "${BUNDLE_OUT}"
fi

echo ""
echo "Flatpak bundle built successfully:"
ls -lh "${BUNDLE_OUT}"
echo ""
echo "Install locally with:"
echo "  flatpak install --user ${BUNDLE_OUT}"
echo "Run with:"
echo "  flatpak run ${APP_ID}"
