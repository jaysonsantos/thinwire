# 0015: Play videos in the app with GStreamer

**Status:** accepted (2026-11-05)

**Date:** 2026-11-05

**Refs:** ADR [0003](0003-main-only-ci-artifacts.md), ADR [0013](0013-ship-all-protocols-agpl-helpers.md)

## Context

The owner asked on 2026-11-05 for video playback "on all platforms that support it". Telegram, WhatsApp, Signal, and Discord send short clips. Most clips are H.264 or H.265 in MP4. Discord also sends VP9 in WebM.

egui has no video player. Two libraries can decode the clips:

- FFmpeg, through `ffmpeg-next` or a similar binding. The app decodes each frame, and it keeps the audio in time with the picture itself.
- GStreamer, through `gstreamer-rs`. A `playbin` pipeline plays the audio and keeps it in time. An `appsink` gives each frame to the app.

The owner preferred GStreamer and accepted FFmpeg.

## Decision

1. The app plays videos with GStreamer, behind the cargo feature `video` of the app.
2. `playbin` plays the file. It plays the audio through its own audio sink. An `appsink` gives RGBA frames, and the app shows each frame as an egui texture in the message row.
3. The app links GStreamer dynamically. A release ships only LGPL parts: core, base, good, and the decoders of the platform (VideoToolbox on macOS, Media Foundation or D3D11 on Windows, VA-API or libav on Linux). A release does not ship `gst-plugins-ugly`, x264, or any GPL plugin.
4. A video downloads when the user presses Play, as a voice note does. The file goes in the folder of the adapter (`thinwire_protocol::voice_files`). A helper sends a handle, not the bytes.
5. Default and public CI jobs stay feature-off. The `release-features` job turns `video` on.
6. A build with no `video` feature shows the video row with a label, as today.

## Consequences

- The macOS and Windows zips must carry the GStreamer runtime, its plugins, and a plugin registry. This adds tens of MB. Each dylib on macOS needs the Developer ID signature before notarization.
- CI on macOS and Windows needs the GStreamer development files for the release build.
- If the macOS packaging spike fails, a new ADR replaces this one with FFmpeg before the video UI work starts.

## Packaging on macOS (2026-11-08)

- The macOS zip has the `video` feature. `scripts/install-gstreamer-macos.sh` installs the runtime package of the official GStreamer 1.28.8 framework on the runner. The script pins its SHA-256, and it writes small pkg-config files for the build.
- `scripts/bundle-gstreamer-macos.sh` copies 18 plugins and the libraries that they need into `Thinwire.app`: the libraries into `Contents/Frameworks` and the plugins into `Contents/PlugIns`. These places have no subfolder, because codesign reads a folder there as a nested bundle. It thins each file to arm64. The runtime adds about 30 MB to the app. The decoders are `applemedia` (VideoToolbox and AudioToolbox), Opus, and libvpx. The app does not ship FFmpeg or a GPL plugin.
- The app scans the plugin folder of the bundle at start. It does not use `gst-plugin-scanner`: GStreamer loads the plugins in the app process.
- The stage step signs each copied file with the signature of the app before notarization.

## Packaging on Linux (2026-12-11)

- The Linux zip has the `video` feature. The CI build installs the GStreamer development packages of Ubuntu 24.04 and links the core, app, and video libraries of GStreamer dynamically. The zip ships no GStreamer file.
- The app uses the GStreamer of the system and its plugin registry. A clip plays only when the system has `playbin` (base), `qtdemux` (good), and an H.264 and AAC decoder (libav or VA-API).
- The Linux app does not start on a system with no GStreamer core and base libraries. This replaces the rule that the Linux zip starts on such a system. Desktop systems with GNOME or KDE have these libraries. The AUR package depends on them.

## Packaging on Windows (2026-12-31)

- The Windows zip has the `video` feature. `scripts/install-gstreamer-windows.sh` installs the official GStreamer 1.28.8 package for MSVC on the runner. The script pins its SHA-256, and it writes small pkg-config files for the build.
- `scripts/bundle-gstreamer-windows.sh` copies 23 plugins into the folder `gstreamer-1.0` and the 28 libraries that they need next to `thinwire.exe`, because Windows looks there when a program starts. It reads the import table of each file, and it stops when a file needs a library that is not in the package or in Windows. The runtime adds about 28 MB to the folder and 9 MB to the archive.
- The decoders are H.264, H.265, and VP9 on the graphics card (`d3d11`), AAC through Media Foundation, Opus, and libvpx (VP8 and VP9). The app does not ship FFmpeg, OpenH264, or a GPL plugin.
- H.264 and H.265 have no software decoder. On a computer whose graphics card or driver does not decode them, for example many virtual machines, such a clip does not play. Windows N needs the Media Feature Pack for AAC.
- The installer of an update is a copy of `thinwire.exe` in `.thinwire-update`. The app copies the libraries there too, because that copy does not start without them.
- Calls (ADR `0019`) use the camera and the H.264 encoder of Media Foundation, WASAPI, `webrtcdsp`, and the H.264 decoder of the graphics card. With no such decoder, the call has sound, but it does not show the other person.
- The CI job `video-windows` builds the app with `video`, starts it with the bundled runtime, plays a WebM clip, and opens a call with test devices. Its runner cannot decode H.264.

## Voice notes and the ringtone (2026-12-31)

- GStreamer is also the speaker of voice notes, audio files, and the ringtone (`app::audio::output`). `rodio`, `cpal`, and ALSA are gone, so the app has one media library on each OS.
- The app decodes these files itself, with `symphonia`, `ogg`, and `opus`, and keeps its limit of 256 MiB for each note. The bundles of macOS and Windows have no plugin for Ogg, WAV, or FLAC. The decoded samples go through an `appsrc` to `autoaudiosink`.
- A build with no `video` feature plays no sound. Each release has `video`.
