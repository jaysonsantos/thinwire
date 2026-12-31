# GStreamer runtime of the macOS and Windows apps

The macOS app plays videos with GStreamer (ADR `0015`). `scripts/bundle-gstreamer-macos.sh` copies a small part of the official GStreamer 1.28.8 framework into `Thinwire.app`: the libraries into `Contents/Frameworks` and the plugins into `Contents/PlugIns`. The app links these libraries dynamically. You can replace each library with a compatible build of the same version.

The Windows app has a small part of the official GStreamer 1.28.8 package for MSVC. `scripts/bundle-gstreamer-windows.sh` copies the libraries next to `thinwire.exe` and the plugins into the folder `gstreamer-1.0`. The app links them dynamically, and you can replace each one in the same way.

## Parts and licenses

| Part | Files on macOS | License | Text |
| --- | --- | --- | --- |
| GStreamer core, base, good, and bad (libraries and plugins) | `Frameworks/libgst*.dylib`, `PlugIns/libgst*.dylib` | LGPL-2.1-or-later | `LGPL-2.1.txt` |
| GLib, GObject, GModule, GIO | `libglib-2.0`, `libgobject-2.0`, `libgmodule-2.0`, `libgio-2.0` | LGPL-2.1-or-later | `LGPL-2.1.txt` |
| gettext runtime (macOS), proxy-libintl (Windows) | `libintl` | LGPL-2.1-or-later, LGPL-2.0-or-later | `LGPL-2.1.txt` |
| ORC | `liborc-0.4` | BSD-2-Clause | `orc-COPYING.txt` |
| PCRE2 | `libpcre2-8` | BSD-3-Clause with the PCRE2 exception | `pcre2-LICENCE.md` |
| libffi | `libffi` | MIT | `libffi-LICENSE.txt` |
| zlib | `libz` | Zlib | `zlib-LICENSE.txt` |
| bzip2 | `libbz2` | bzip2-1.0.6 | `bzip2-COPYING.txt` |
| Opus | `libopus` | BSD-3-Clause | `opus-COPYING.txt` |
| libvpx | `libvpx` | BSD-3-Clause, with a patent grant | `libvpx-LICENSE.txt`, `libvpx-PATENTS.txt` |
| WebRTC audio processing (Windows only) | inside `gstwebrtcdsp.dll` | BSD-3-Clause | `webrtc-audio-processing-COPYING.txt` |
| libjpeg-turbo (Windows only) | `jpeg8.dll` | IJG and BSD-3-Clause | `libjpeg-turbo-LICENSE.md` |
| MoltenVK (macOS only) | `libMoltenVK` | Apache-2.0 | `MoltenVK-LICENSE.txt` |

The Windows files are the same parts: `gst*.dll`, `glib-2.0-0.dll`, `gobject-2.0-0.dll`, `gmodule-2.0-0.dll`, `gio-2.0-0.dll`, `intl-8.dll`, `orc-0.4-0.dll`, `pcre2-8-0.dll`, `ffi-7.dll`, `z-1.dll`, `bz2.dll`, and `opus-0.dll`. libvpx is inside `gstvpx.dll`.

The app does not ship a plugin of `gst-plugins-ugly`, a GPL plugin, x264, or FFmpeg. The decoders of H.264, H.265, and AAC are the VideoToolbox and AudioToolbox decoders of macOS (`applemedia`). On Windows they are the decoder of the graphics card (`d3d11`) and Media Foundation (`mediafoundation`).

## Source

The binaries come from the official package `gstreamer-1.0-1.28.8-universal.pkg` at <https://gstreamer.freedesktop.org/data/pkg/osx/1.28.8/>. `scripts/install-gstreamer-macos.sh` pins its SHA-256. The Windows binaries come from `gstreamer-1.0-msvc-x86_64-1.28.8.exe` at <https://gstreamer.freedesktop.org/data/pkg/windows/1.28.8/msvc/>, and `scripts/install-gstreamer-windows.sh` pins its SHA-256. The source of each part is at <https://gstreamer.freedesktop.org/src/> and in the Cerbero build recipes of tag `1.28.8` at <https://gitlab.freedesktop.org/gstreamer/cerbero>. On request, the maintainer of Thinwire sends a copy of the source of each LGPL part for three years after the release.

This software is based in part on the work of the Independent JPEG Group.
