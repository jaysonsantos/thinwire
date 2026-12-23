#!/usr/bin/env bash
# The full check: every package compiles, has no lint warning, and passes its tests.
# Then a random walk goes through the window of every demo scenario, with no screen.
set -euo pipefail
cd "$(dirname "$0")/.."

readonly PACKAGES=(model core telegram discord slack helper host prefs qr cards update control emoji desk)
# The host tests and the walk use folders of their own, and no keychain.
home=$(mktemp -d)
trap 'rm -rf "$home"' EXIT
export XDG_DATA_HOME=$home/data XDG_CONFIG_HOME=$home/config XDG_CACHE_HOME=$home/cache THINWIRE_KEYRING=memory
export THINWIRE_AUDIO_SINK=fakesink

for name in "${PACKAGES[@]}"; do
    echo "== $name"
    scripts/blood check "$name"
    scripts/blood lint "$name"
    scripts/blood test "$name"
done
scripts/build.sh --dev
for seed in 1 2 3; do
    build/thinwire --walk "$seed" 200
done
echo "All good."
