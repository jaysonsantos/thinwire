#!/usr/bin/env bash
# The checks of host/c that the Blood tests cannot do: the C code under the sanitizers, the desktop on a
# private D-Bus with a stand-in desktop, and TDLib. Everything is in a new folder, with a keychain in memory.
#
#   scripts/host-checks.sh [stress|desktop|keys|media|td]...
set -euo pipefail
cd "$(dirname "$0")/.."

work=$(mktemp -d "${XDG_RUNTIME_DIR:-/var/tmp}/thinwire-host-checks.XXXXXX")
trap 'rm -rf "$work"' EXIT
export HOME="$work/home" XDG_DATA_HOME="$work/data" XDG_CONFIG_HOME="$work/config" XDG_CACHE_HOME="$work/cache"
export THINWIRE_KEYRING=memory THINWIRE_AUDIO_SINK=fakesink
export XDG_RUNTIME_DIR="$work/run"
mkdir -m 700 "$XDG_RUNTIME_DIR"
mkdir "$HOME" "$XDG_DATA_HOME" "$XDG_CONFIG_HOME" "$XDG_CACHE_HOME"
unset DBUS_SESSION_BUS_ADDRESS DISPLAY WAYLAND_DISPLAY

flags=(-std=c23 -D_GNU_SOURCE -Wall -Wextra -pthread -g -O1 -Ihost/c -Ihost/checks)
read -ra packages <<<"$(pkg-config --cflags --libs libcurl libsecret-1 gio-unix-2.0 gstreamer-app-1.0)"

build() { # name of the check, name of the program, sanitizers
    clang "${flags[@]}" ${3:+"-fsanitize=$3"} -fno-omit-frame-pointer -fno-sanitize-recover=all \
        host/c/*.c "host/checks/$1.c" -o "$work/$2" "${packages[@]}" -lm
}

export ASAN_OPTIONS=detect_leaks=1:abort_on_error=1 UBSAN_OPTIONS=print_stacktrace=1
export LSAN_OPTIONS="suppressions=$PWD/host/checks/leaks.supp:print_suppressions=0"
export TSAN_OPTIONS="halt_on_error=1:suppressions=$PWD/host/checks/races.supp"

# A bus with no service files: nothing of the desktop of the user can start on it.
printf '%s\n' '<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"' \
    '"http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">' \
    "<busconfig><type>session</type><listen>unix:dir=$work</listen><auth>EXTERNAL</auth>" \
    '<policy context="default"><allow send_destination="*" eavesdrop="true"/><allow eavesdrop="true"/>' \
    '<allow own="*"/></policy></busconfig>' >"$work/bus.conf"

checks=("$@")
[[ $# -gt 0 ]] || checks=(stress desktop keys media td)
for check in "${checks[@]}"; do
    case "$check" in
    stress)
        build stress stress-asan address,undefined
        build stress stress-tsan thread
        mkdir "$work/a" "$work/t"
        "$work/stress-asan" "$work/a" "${ROUNDS:-12}"
        "$work/stress-tsan" "$work/t" "${ROUNDS:-12}"
        ;;
    desktop)
        build desktop desktop address,undefined
        mkdir "$work/d"
        dbus-run-session --config-file="$work/bus.conf" -- host/checks/desktop.sh "$work/desktop" "$work/d"
        ;;
    keys)
        build keys keys address,undefined
        mkdir "$work/k"
        # The hosts of the other checks keep their secrets in memory. This one has a keyring of its own.
        env -u THINWIRE_KEYRING dbus-run-session --config-file="$work/bus.conf" -- host/checks/keys.sh "$work/keys" "$work/k"
        ;;
    media)
        build media media address,undefined
        mkdir "$work/m"
        "$work/media" "$work/m" "$PWD/host/fixtures/clip.mp4"
        ranks=$(printf '%s:NONE,' avdec_h264 openh264dec vah264dec vulkanh264dec nvh264dec v4l2h264dec v4l2slh264dec)
        GST_PLUGIN_FEATURE_RANK=$ranks "$work/media" "$work/m" "$PWD/host/fixtures/clip.mp4" none
        ;;
    td)
        build td td ""
        mkdir "$work/td-data"
        "$work/td" "$work/td-data"
        ;;
    *)
        echo "unknown check: $check" >&2
        exit 2
        ;;
    esac
done
