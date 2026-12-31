#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
cargo metadata --locked --format-version 1 --all-features >/dev/null
nix shell --inputs-from . nixpkgs#crate2nix -c crate2nix generate \
  --output "$tmp/Cargo.nix" --crate-hashes "$tmp/crate-hashes.json"
cat "$tmp/crate-hashes.json" > crate-hashes.json
printf '\n' >> crate-hashes.json
