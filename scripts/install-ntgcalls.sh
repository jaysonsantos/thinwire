#!/usr/bin/env bash
# Install the pinned ntgcalls library for the Telegram call helper (ADR 0020).
#
#   scripts/install-ntgcalls.sh
#
# The script checks the SHA-256 of the release. In GitHub Actions the next
# steps get NTGCALLS_LIB_DIR. Elsewhere the script prints the export line.
#
# macOS gets the shared library, and NTGCALLS_DYLIB=1 tells `ntgcalls-sys` so:
# no linker reads the static one (crates/thinwire-telegram-calls/build.rs).
# Linux and Windows get the static library.
#
# The Windows library uses the static C runtime. Build the helper there with
# RUSTFLAGS="-C target-feature=+crt-static", so that it has one C runtime.
#
# Environment:
#   NTGCALLS_DIR  where to put the release (default: the user cache folder)
set -euo pipefail

version=3.0.7
kind=static
case "$(uname -s)-$(uname -m)" in
  Linux-x86_64)
    asset=linux-x86_64
    sha256=8b4b2d1421780f626b231e607134d9bfe752211ea7bbf753b4cd259223727d01
    ;;
  Linux-aarch64)
    asset=linux-arm64
    sha256=d60d9a6c971b4e18d490a23b69e0a3294fe2b70620657bfecc28dae38883224d
    ;;
  Darwin-arm64)
    asset=macos-arm64
    kind=shared
    sha256=3977496e1e497924991fec215d32fdf3c35545959f4bb622fefb6bd6467d9b70
    ;;
  MINGW*-x86_64 | MSYS*-x86_64)
    asset=windows-x86_64
    sha256=f2367a3ab9cbe845608fb701cd854b17255edeadbedafb9cb59353d8721d502e
    ;;
  *)
    echo "::error::No pinned ntgcalls release for $(uname -s) $(uname -m)."
    exit 1
    ;;
esac

dest="${NTGCALLS_DIR:-${XDG_CACHE_HOME:-$HOME/.cache}/thinwire-build/ntgcalls-${version}-${kind}}"
if [[ "$(cat "$dest/.sha256" 2>/dev/null || true)" != "$sha256" ]]; then
  work="$(mktemp -d)"
  trap 'rm -rf "$work"' EXIT
  url="https://github.com/pytgcalls/ntgcalls/releases/download/v${version}/ntgcalls.${asset}-${kind}_libs.zip"
  curl --fail --silent --show-error --location --retry 3 --output "$work/ntgcalls.zip" "$url"
  if command -v sha256sum >/dev/null 2>&1; then
    got="$(sha256sum "$work/ntgcalls.zip" | cut -d' ' -f1)"
  else
    got="$(shasum -a 256 "$work/ntgcalls.zip" | cut -d' ' -f1)"
  fi
  if [[ "$got" != "$sha256" ]]; then
    echo "::error::The ntgcalls archive has SHA-256 ${got}. The pinned value is ${sha256}."
    exit 1
  fi
  mkdir -p "$dest"
  # The Windows runner image has no `unzip` (see scripts/install-protoc.sh).
  # `tar.exe` of Windows reads a zip.
  if command -v unzip >/dev/null 2>&1; then
    unzip -qo "$work/ntgcalls.zip" -d "$dest"
  else
    /c/Windows/System32/tar.exe -xf "$(cygpath -w "$work/ntgcalls.zip")" -C "$(cygpath -w "$dest")"
  fi
  printf '%s\n' "$sha256" >"$dest/.sha256"
fi

# The linker of Windows needs a Windows path: C:/..., not /c/...
if command -v cygpath >/dev/null 2>&1; then
  dest="$(cygpath -m "$dest")"
fi
settings=("NTGCALLS_LIB_DIR=${dest}/lib")
if [[ "$kind" == shared ]]; then
  settings+=("NTGCALLS_DYLIB=1")
fi
if [[ -n "${GITHUB_ENV:-}" ]]; then
  printf '%s\n' "${settings[@]}" >>"$GITHUB_ENV"
else
  printf 'export %s\n' "${settings[@]}"
fi
