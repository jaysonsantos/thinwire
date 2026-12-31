#!/usr/bin/env bash
# Copy a small GStreamer runtime next to thinwire.exe (ADR 0015).
#
# Usage: scripts/bundle-gstreamer-windows.sh <payload folder> [<GStreamer root>]
#
# The app links GStreamer when the `video` feature is on. This script does
# nothing when thinwire.exe does not link it, so a build with no `video`
# feature stages as before.
#
# The libraries go next to thinwire.exe, because Windows looks there when a
# program starts. The plugins go to the folder gstreamer-1.0, which the app
# scans at start (crates/thinwire/src/app/video/player.rs). Only the plugins
# in `plugins` below are copied, with the libraries that they need. All of
# them are LGPL GStreamer parts or permissive libraries. No plugin of
# gst-plugins-ugly, no GPL plugin, no x264, no OpenH264, and no FFmpeg is
# copied. The installer of an update copies the libraries too
# (crates/thinwire/src/update/win_install.rs).
set -euo pipefail

payload="${1:?usage: bundle-gstreamer-windows.sh <payload folder> [<GStreamer root>]}"
gst_root="${2:-${GSTREAMER_ROOT:-C:/gstreamer}}"
script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
repo_root="$(cd "$script_dir/.." && pwd)"

# playbin with an appsink, MP4 and WebM, H.264, H.265 and VP9 on the graphics
# card (d3d11), AAC through Media Foundation, Opus, VP8 and VP9 with libvpx,
# and sound through WASAPI. For calls (ADR 0019): the camera and the H.264
# encoder of Media Foundation, videorate, audiotestsrc, webrtcdsp (no echo),
# and jpeg, because many cameras give JPEG pictures.
plugins=(
  coreelements
  playback
  typefindfunctions
  pbtypes
  app
  videoconvertscale
  audioconvert
  audioresample
  volume
  autodetect
  wasapi2
  isomp4
  matroska
  d3d11
  mediafoundation
  videoparsersbad
  audioparsers
  opus
  vpx
  videorate
  audiotestsrc
  webrtcdsp
  jpeg
)

if command -v python3 >/dev/null 2>&1; then
  py=python3
elif command -v python >/dev/null 2>&1; then
  py=python
else
  echo "::error::Need python3 or python to read the imports of the Windows files."
  exit 1
fi

"$py" - "$payload" "$gst_root" "${plugins[@]}" <<'PY'
import shutil
import struct
import sys
from pathlib import Path

payload, root, plugins = Path(sys.argv[1]), Path(sys.argv[2]), sys.argv[3:]
PLUGIN_DIR = "gstreamer-1.0"
# Libraries of Windows and of the Visual C++ runtime. The app and the helpers
# need the Visual C++ runtime too, so the payload does not carry it.
SYSTEM = {
    "advapi32", "avrt", "d2d1", "d3d11", "dnsapi", "dwmapi", "dxgi", "gdi32",
    "iphlpapi", "kernel32", "mf", "mfplat", "mfreadwrite", "mmdevapi",
    "msvcp140", "ole32", "oleaut32", "shell32", "shlwapi", "user32",
    "vcruntime140", "vcruntime140_1", "winmm", "ws2_32",
}


def fail(text):
    raise SystemExit(f"::error::{text}")


def imports(path):
    """The names of the DLLs in the import table of a 64-bit PE file."""
    data = path.read_bytes()
    pe = struct.unpack_from("<I", data, 0x3C)[0]
    if data[:2] != b"MZ" or data[pe:pe + 4] != b"PE\0\0":
        fail(f"{path.name} is not a Windows program or library.")
    count, optional = struct.unpack_from("<H12xH", data, pe + 6)
    header = pe + 24
    if struct.unpack_from("<H", data, header)[0] != 0x20B:
        fail(f"{path.name} is not a 64-bit file.")
    sections = [
        struct.unpack_from("<IIII", data, header + optional + 40 * index + 8)
        for index in range(count)
    ]

    def offset(address):
        for virtual_size, virtual, raw_size, raw in sections:
            if virtual <= address < virtual + max(virtual_size, raw_size):
                return raw + address - virtual
        fail(f"{path.name} has an address outside its sections.")

    table = struct.unpack_from("<I", data, header + 112 + 8)[0]
    names = []
    entry = offset(table) if table else None
    while entry is not None:
        name = struct.unpack_from("<I", data, entry + 12)[0]
        if name == 0:
            break
        start = offset(name)
        names.append(data[start:data.index(b"\0", start)].decode("ascii").lower())
        entry += 20
    return names


app = imports(payload / "thinwire.exe")
if "gstreamer-1.0-0.dll" not in app:
    print("GStreamer: the app does not link it. Nothing to bundle.")
    raise SystemExit(0)
if not (root / "bin/gstreamer-1.0-0.dll").is_file():
    fail(f"The app links GStreamer, but {root} has no gstreamer-1.0-0.dll.")

libraries = {path.name.lower(): path for path in (root / "bin").glob("*.dll")}
(payload / PLUGIN_DIR).mkdir(exist_ok=True)
queue = [(name, payload) for name in app if name in libraries]
for plugin in plugins:
    source = root / "lib/gstreamer-1.0" / f"gst{plugin}.dll"
    if not source.is_file():
        fail(f"GStreamer plugin {source.name} is missing in {root}.")
    target = payload / PLUGIN_DIR / source.name
    shutil.copyfile(source, target)
    queue += [(name, target) for name in imports(target)]

copied, size = set(), 0
while queue:
    name, user = queue.pop()
    if name in copied:
        continue
    if name not in libraries:
        if name.removesuffix(".dll") in SYSTEM or name.startswith("api-ms-win-"):
            continue
        fail(f"{user.name} links {name}, which is not in GStreamer or in Windows.")
    copied.add(name)
    target = payload / libraries[name].name
    shutil.copyfile(libraries[name], target)
    queue += [(needed, target) for needed in imports(target)]

for path in [*payload.glob("*.dll"), *(payload / PLUGIN_DIR).iterdir()]:
    size += path.stat().st_size
print(
    f"GStreamer: bundled {len(copied)} libraries and {len(plugins)} plugins "
    f"({size / 1e6:.0f} MB) from {root}"
)
PY

if [[ ! -d "$payload/gstreamer-1.0" ]]; then
  exit 0
fi
notices="$payload/THIRD_PARTY_NOTICES"
mkdir -p "$notices"
for notice in "$repo_root"/third_party/gstreamer/*; do
  # MoltenVK is in the macOS app only.
  if [[ "$(basename "$notice")" != MoltenVK-* ]]; then
    cp "$notice" "$notices/gstreamer-$(basename "$notice")"
  fi
done
