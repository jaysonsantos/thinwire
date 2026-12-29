#!/usr/bin/env bash
# ADR 0010: thinwire-core must not pull a GUI toolkit into its build.
set -euo pipefail

script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$(dirname "$script_dir")"

# Default features only, as public CI builds. Never `--all-features`: it turns
# on `telegram-tdlib`, which downloads TDLib (public CI stays feature-off).
# The core features only forward to thinwire-protocol, not to a GUI crate.
tree="$(cargo tree -p thinwire-core --edges normal,build --prefix none)"
if grep -E '^(egui|eframe|winit|epaint|egui-winit|egui_glow)[ @]' <<<"$tree"; then
  echo "thinwire-core depends on a GUI toolkit crate (ADR 0010)" >&2
  exit 1
fi
if grep -E '^(rodio|cpal|symphonia)[ @]' <<<"$tree"; then
  echo "thinwire-core depends on an audio playback crate" >&2
  exit 1
fi
if grep -E '^thinwire-(signal|whatsapp)[ @]' <<<"$tree"; then
  echo "thinwire-core depends on an AGPL protocol crate (ADR 0013)" >&2
  exit 1
fi

playback="$(grep -R -n -E --include='*.rs' 'use (rodio|cpal|symphonia)\b' crates || true)"
# The player of voice files, and the ringtone of a call (ADR 0019).
allowed=(
  "crates/thinwire/src/app/audio/engine.rs"
  "crates/thinwire/src/app/call/ring.rs"
)
if [[ -n "$playback" ]]; then
  while IFS= read -r hit; do
    file="${hit%%:*}"
    if [[ " ${allowed[*]} " != *" $file "* ]]; then
      echo "audio playback import outside ${allowed[*]}: $hit" >&2
      exit 1
    fi
  done <<<"$playback"
fi
