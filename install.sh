#!/bin/sh
# hakokeel installer: downloads the release binary and verifies its SHA-256.
set -eu
REPO="Negi000/hakokeel"
case "$(uname -m)" in x86_64) A=x86_64;; aarch64|arm64) A=aarch64;; *) echo "unsupported arch" >&2; exit 1;; esac
DEST="${HAKOKEEL_BIN_DIR:-/usr/local/bin}"; [ -w "$DEST" ] || DEST="$HOME/.local/bin"; mkdir -p "$DEST"
T=$(mktemp -d); trap 'rm -rf "$T"' EXIT
B="https://github.com/$REPO/releases/latest/download/hakokeel-linux-$A"
curl -fsSL "$B" -o "$T/hakokeel"; curl -fsSL "$B.sha256" -o "$T/sum"
[ "$(sha256sum "$T/hakokeel" | cut -d' ' -f1)" = "$(cut -d' ' -f1 "$T/sum")" ] || { echo "checksum mismatch" >&2; exit 1; }
install -m 0755 "$T/hakokeel" "$DEST/.hakokeel.tmp.$$"
mv -f "$DEST/.hakokeel.tmp.$$" "$DEST/hakokeel"
echo "installed $DEST/hakokeel"
