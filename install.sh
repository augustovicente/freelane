#!/bin/sh
# lanemux installer. Resolves this machine, downloads the matching GitHub
# Release archive, verifies its sha256, and installs one binary.
set -eu

REPO="augustovicente/lanemux"
VERSION="${LANEMUX_VERSION:-latest}"
OS="${LANEMUX_OS:-$(uname -s)}"
ARCH="${LANEMUX_ARCH:-$(uname -m)}"

case "$OS:$ARCH" in
  Darwin:arm64|Darwin:aarch64) TARGET="aarch64-apple-darwin" ;;
  Darwin:x86_64|Darwin:amd64) TARGET="x86_64-apple-darwin" ;;
  Linux:aarch64|Linux:arm64) TARGET="aarch64-unknown-linux-gnu" ;;
  Linux:x86_64|Linux:amd64) TARGET="x86_64-unknown-linux-gnu" ;;
  *)
    echo "lanemux: unsupported platform ${OS}/${ARCH}" >&2
    echo "Supported: macOS arm64/x86_64, Linux arm64/x86_64." >&2
    exit 1
    ;;
esac

if [ -n "${LANEMUX_RELEASE_BASE:-}" ]; then
  BASE="${LANEMUX_RELEASE_BASE%/}"
else
  if [ "$VERSION" = "latest" ]; then
    BASE="https://github.com/${REPO}/releases/latest/download"
  else
    BASE="https://github.com/${REPO}/releases/download/${VERSION}"
  fi
fi

ARCHIVE="lanemux-${TARGET}.tar.xz"
ARCHIVE_URL="${BASE}/${ARCHIVE}"
CHECKSUM_URL="${ARCHIVE_URL}.sha256"

TMP="$(mktemp -d 2>/dev/null || mktemp -d -t lanemux)"
trap 'rm -rf "$TMP"' EXIT INT TERM

fetch() {
  case "$1" in
    http://*|https://*)
      curl --proto '=https' --tlsv1.2 -fsSL -o "$2" "$1"
      ;;
    file://*)
      cp "${1#file://}" "$2"
      ;;
    *)
      cp "$1" "$2"
      ;;
  esac
}

echo "lanemux: downloading ${ARCHIVE}"
fetch "$ARCHIVE_URL" "${TMP}/${ARCHIVE}"
fetch "$CHECKSUM_URL" "${TMP}/${ARCHIVE}.sha256"

expected="$(awk 'NR==1 {print $1}' "${TMP}/${ARCHIVE}.sha256")"
if command -v shasum >/dev/null 2>&1; then
  actual="$(shasum -a 256 "${TMP}/${ARCHIVE}" | awk '{print $1}')"
elif command -v sha256sum >/dev/null 2>&1; then
  actual="$(sha256sum "${TMP}/${ARCHIVE}" | awk '{print $1}')"
else
  echo "lanemux: no sha256 tool (need shasum or sha256sum)" >&2
  exit 1
fi

if [ -z "$expected" ] || [ "$expected" != "$actual" ]; then
  echo "lanemux: checksum mismatch for ${ARCHIVE}" >&2
  exit 1
fi

tar -xJf "${TMP}/${ARCHIVE}" -C "${TMP}"
BINARY="$(find "${TMP}" -type f -name lanemux | head -n 1)"
if [ -z "$BINARY" ]; then
  echo "lanemux: archive did not contain a lanemux binary" >&2
  exit 1
fi

if [ -n "${LANEMUX_INSTALL_DIR:-}" ]; then
  PREFIX="${LANEMUX_INSTALL_DIR}"
elif mkdir -p /usr/local/bin 2>/dev/null && [ -w /usr/local/bin ]; then
  PREFIX="/usr/local/bin"
else
  PREFIX="${HOME}/.local/bin"
fi
mkdir -p "$PREFIX"
install -m 0755 "$BINARY" "${PREFIX}/lanemux"
echo "lanemux: installed ${PREFIX}/lanemux"

# The on-device bridge is macOS-only. Linux archives do not contain it.
HELPER="$(find "${TMP}" -type f -name lanemux-apple | head -n 1)"
if [ -n "$HELPER" ]; then
  install -m 0755 "$HELPER" "${PREFIX}/lanemux-apple"
  echo "lanemux: installed ${PREFIX}/lanemux-apple"
else
  echo "lanemux: no Apple bridge in this archive (macOS-only; Apple stays unavailable)"
fi
echo "next: lanemux init"
