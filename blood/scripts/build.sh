#!/usr/bin/env bash
# Builds thinwire into build/thinwire. `--dev` makes a fast build with no optimization.
set -euo pipefail
cd "$(dirname "$0")/.."
# The fonts and the pictures of the program are the ones of the Rust app.
# Each copy is a new file: a program that runs has the old font mapped.
mkdir -p build/assets/demo
cp --remove-destination ../crates/thinwire/assets/fonts/InterVariable.ttf build/assets/Inter.ttf
cp --remove-destination ../crates/thinwire/assets/icon-256.png build/assets/icon-256.png
cp --remove-destination ../crates/thinwire-notify/assets/{tile,badge}-*.png build/assets/
cp --remove-destination ../crates/thinwire-core/assets/{avatar-milo,photo-mini,photo-tall,photo-wide}.png build/assets/demo/
scripts/blood build desk -o build/thinwire "$@"
