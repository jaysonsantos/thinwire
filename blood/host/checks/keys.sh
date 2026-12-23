#!/usr/bin/env bash
# Runs inside the private bus of host-checks.sh, with a home of its own: a new keyring with invented values.
set -euo pipefail
program=$1 dir=$2
printf 'check' | gnome-keyring-daemon --foreground --unlock --components=secrets >/dev/null 2>&1 &
keyring=$!
trap 'kill "$keyring" 2>/dev/null || true' EXIT
until dbus-send --session --print-reply --dest=org.freedesktop.secrets /org/freedesktop/secrets \
    org.freedesktop.DBus.Peer.Ping >/dev/null 2>&1; do
    kill -0 "$keyring"
    sleep 0.05
done
put() { printf '%s' "$2" | secret-tool store --label=Thinwire service thinwire username "$1"; }
entries() { for name in "${names[@]}"; do secret-tool lookup service thinwire username "$name"; echo; done; }
names=(discord.bot_token 'discord.bot_token#1' telegram.session telegram.db_key whatsapp.store_key)
put discord.bot_token rust-token
put 'discord.bot_token#1' rust-token-1
for name in telegram.session telegram.db_key whatsapp.store_key; do put "$name" "rust-$name"; done
before=$(entries)
"$program" "$dir"
[[ $(entries) == "$before" ]] || { echo "an entry of the Rust program changed" >&2; exit 1; }
