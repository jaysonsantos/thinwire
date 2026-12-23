#!/usr/bin/env bash
# Runs inside the private bus of host-checks.sh: the stand-in desktop, then the check.
set -euo pipefail
program=$1 dir=$2
here=$(cd "$(dirname "$0")" && pwd)
mkdir "$dir/bin"
# shellcheck disable=SC2016 # the stand-in expands them
printf '#!/bin/sh\nprintf "open %%s %%s\\n" "$#" "$1" >>"%s/desktop.log"\n' "$dir" >"$dir/bin/xdg-open"
printf '#!/bin/sh\n[ "$*" = "--no-newline --type image/png" ] && printf "PNG\\000BYTES"\n' >"$dir/bin/wl-paste"
chmod +x "$dir/bin/"*
export DBUS_SYSTEM_BUS_ADDRESS=$DBUS_SESSION_BUS_ADDRESS
python3 "$here/desktop.py" "$dir/desktop.log" &
desktop=$!
trap 'kill "$desktop" 2>/dev/null || true' EXIT
until [[ -s "$dir/desktop.log" ]]; do
    kill -0 "$desktop"
    sleep 0.05
done
PATH="$dir/bin:$PATH" WAYLAND_DISPLAY=none "$program" "$dir"
