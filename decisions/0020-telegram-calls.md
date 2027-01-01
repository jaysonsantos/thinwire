# 0020: Telegram voice and video calls

**Status:** proposed (2026-12-30)

**Date:** 2026-12-30

**Refs:** ADR [0006](0006-live-tdlib.md), ADR [0012](0012-agpl-helper-process.md), ADR [0019](0019-whatsapp-calls.md), issues #492, #493, #495, #499

## Context

TDLib has the signals of a one-to-one call: `createCall`, `acceptCall`, `discardCall`, `sendCallSignalingData`, `updateCall`, and `updateNewCallSignalingData`. It also makes the key. It does not carry sound or pictures. `callStateReady` gives the servers, the key, and the parameters for a media library.

ntgcalls 3.0.7 (LGPL-3.0-only) is such a library, on WebRTC, with a Rust crate. It takes a key that is already made (`skip_exchange`). A test on Linux x86_64 (2026-12-30) ran two engines against each other on one computer: sound and pictures of 640x480 crossed in both directions with each protocol version that the library has (8.0.0, 9.0.0, 12.0.0, 13.0.0).

The shared library of ntgcalls exports its inner symbols. On the test computer, 1723 of them have the name of a GLib function and 444 the name of a GObject function. The app loads GLib for GStreamer.

## Decision

1. ntgcalls runs in a program of its own, `thinwire-telegram-calls-helper`. The app never links it.
2. TDLib and every signal of a call stay in the Telegram adapter of the app. The helper has no Telegram session. It gets the key and the servers of one call.
3. One helper process runs for one call. It starts when the user calls or answers, and it ends with the call. An incoming call that rings starts no helper.
4. No sound and no picture goes through the pipe (owner choice, 2026-12-30). The pipe has small JSON lines for the control of the call: the parameters, the signals, mute, the devices, the camera, the number of a new picture, and the state.
5. The helper opens the microphone and the speaker, through ntgcalls. The user chooses them in Settings > Calls, as for a WhatsApp call, and the app sends the names. The app opens no sound device for a Telegram call. The window stays in the app, and the rule of one call over all accounts stays (ADR 0019).
6. The library is a pinned release with a pinned SHA-256 (`scripts/install-ntgcalls.sh`). The build script of `ntgcalls-sys` can also download it, but it checks no hash, so a release build always sets `NTGCALLS_LIB_DIR`. The Windows library uses the static C runtime, so the helper is built there with `+crt-static`. On macOS the helper links the shared library, and the app bundle has it in `Contents/Frameworks` (`scripts/bundle-ntgcalls-macos.sh`): no linker reads the static macOS library of 3.0.7. The linker of Apple stops with an assertion, and `lld` finds broken thread-local relocations. The helper is a process of its own, so the exported symbols of the shared library do no harm.
7. The app owns the camera and the window, and the helper owns the video codec. The pictures (I420) go through one shared file (`thinwire_ipc::PictureLink`) with four places for each direction. It has mode `0600`, and it is in `XDG_RUNTIME_DIR`, which is memory on Linux. The helper removes its name when it opens it. Both sides read and write at a position, with no memory map, so this needs no `unsafe` code. A late reader skips a picture. The camera sends 640x480 at 20 pictures each second. A picture larger than 1920x1088 does not show.
8. The archives for Linux, macOS (Apple silicon), and Windows have the feature `telegram-calls` and the helper (2026-12-31). `scripts/stage-helper.sh` puts the helper and its license texts into each one.
9. One-to-one calls only. A build with no `video` feature has voice calls only. The screen of the other person does not show yet.

## Consequences

- With no `XDG_RUNTIME_DIR` (macOS, for example), the picture file is in the temporary folder of the user, and the OS can write a part of it to the disk before it goes away.
- LGPL-3.0: the helper is its own program with public source, so a user can build it again with another ntgcalls. An archive ships the license text and the notices of the library.
- ntgcalls does not remove echo. With a speaker in place of a headset, the other person can hear their own voice. A WhatsApp call does not have this limit on Linux, because the app removes the echo there.
- macOS asks for the microphone. The helper is in the app bundle and has its own microphone entitlement, but this is not tested with a real call yet.
- ntgcalls has no prebuilt library for macOS on Intel. That build has no Telegram calls. The library for Apple silicon is built for macOS 14 or later, and the app starts on macOS 11, so a call on macOS 11 to 13 can fail.
- ntgcalls is not a Telegram product. A new version of the official apps can stop calls until the library follows.
- With peer-to-peer allowed, the other person can learn the IP address of the user. The privacy setting of the Telegram account decides (`allow_p2p`), and the helper follows it.
