#!/usr/bin/env bash
# Install the official GStreamer for MSVC on a Windows runner (ADR 0015).
#
# Usage: scripts/install-gstreamer-windows.sh <pkg-config folder>
#
# The release build of the app links GStreamer from this package, and
# scripts/bundle-gstreamer-windows.sh copies a small part of it next to
# thinwire.exe. The version and the SHA-256 of the package are pinned.
#
# The script writes small pkg-config files in <pkg-config folder>, as
# install-gstreamer-macos.sh does, and puts the pkg-config.exe of the package
# there. A build step sets PKG_CONFIG and PKG_CONFIG_PATH to them. That
# program sees only these files, so no other crate links a library of the
# package (zlib, for example).
#
# Environment:
#   GSTREAMER_ROOT  where to install (default: C:/gstreamer)
set -euo pipefail

pc_dir="${1:?usage: install-gstreamer-windows.sh <pkg-config folder>}"
version=1.28.8
# The GLib version of the GStreamer 1.28.8 package.
glib_version=2.82.4
base="https://gstreamer.freedesktop.org/data/pkg/windows/${version}/msvc"
package="gstreamer-1.0-msvc-x86_64-${version}.exe"
sha=e4c41ee6ee9c6c32a45d198463ec08d79bac3bd5fa58adc93d13fe4a08abc9d9
root="${GSTREAMER_ROOT:-C:/gstreamer}"

case "$(uname -s)-$(uname -m)" in
  MINGW*-x86_64 | MSYS*-x86_64) ;;
  *)
    echo "::error::install-gstreamer-windows.sh runs in Git Bash on Windows x86_64 only."
    exit 1
    ;;
esac

pc_dir="$(cygpath -u "$pc_dir")"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

# The server sometimes ends a transfer early. Continue the same file.
for try in 1 2 3 4 5 6; do
  if curl -fsSL --http1.1 -C - --retry 3 --retry-all-errors -o "$work/$package" "$base/$package"; then
    break
  fi
  echo "download of ${package} stopped (try ${try}); continuing"
  sleep 5
done
if ! printf '%s  %s\n' "$sha" "$work/$package" | sha256sum -c - >/dev/null; then
  echo "::error::The SHA-256 of ${package} is not the pinned value."
  exit 1
fi

# Inno Setup. Git Bash must not change the options into paths.
MSYS2_ARG_CONV_EXCL='*' "$work/$package" /VERYSILENT /SUPPRESSMSGBOXES /NORESTART /SP- \
  /ALLUSERS "/DIR=$(cygpath -w "$root")"

# One pkg-config file for each library that a gstreamer-rs crate links.
write_pc() {
  local name="$1" lib="$2" pc_version="$3"
  if [[ ! -f "$root/lib/${lib}.lib" ]]; then
    echo "::error::The GStreamer package has no ${lib}.lib."
    exit 1
  fi
  cat >"$pc_dir/${name}.pc" <<EOF
libdir=${root}/lib

Name: ${name}
Description: ${name} of the GStreamer ${version} package
Version: ${pc_version}
Libs: -L\${libdir} -l${lib}
Cflags:
EOF
}

mkdir -p "$pc_dir"
write_pc glib-2.0 glib-2.0 "$glib_version"
write_pc gobject-2.0 gobject-2.0 "$glib_version"
write_pc gio-2.0 gio-2.0 "$glib_version"
write_pc gstreamer-1.0 gstreamer-1.0 "$version"
write_pc gstreamer-base-1.0 gstbase-1.0 "$version"
write_pc gstreamer-app-1.0 gstapp-1.0 "$version"
write_pc gstreamer-video-1.0 gstvideo-1.0 "$version"

cp "$root/bin/pkg-config.exe" "$pc_dir/pkg-config.exe"
PKG_CONFIG_PATH="$(cygpath -w "$pc_dir")" "$pc_dir/pkg-config.exe" --libs gstreamer-video-1.0 glib-2.0
echo "GStreamer ${version} installed at ${root}"
