# 0019: WhatsApp voice and video calls

**Status:** proposed (2026-12-29)

**Date:** 2026-12-29

**Refs:** ADR [0012](0012-agpl-helper-process.md), ADR [0013](0013-ship-all-protocols-agpl-helpers.md), ADR [0014](0014-multiple-accounts.md), ADR [0015](0015-video-playback-gstreamer.md), issues #492, #493, #496, #500

## Context

A contributor asked on 2026-12-29 that the WhatsApp account receives and makes video calls, that the user chooses the camera and the microphone, and that the call window floats. The contributor named ZapZap as an example. ZapZap has no call code: it shows WhatsApp Web in a browser engine, and this app has no browser engine.

The pinned revision of `whatsapp-rust` has a call client (feature `voip`): the signals of a call, SRTP, and the audio codec. It is AGPL-linked code, so it can run only in the helper. It opens no device and has no video codec.

Issues #493, #496 and #500 plan another split: the helper owns the devices and the H.264 encoder, and the media does not go through the pipe. This ADR differs from that plan. GStreamer, the device choice, and the window are already in the MIT app, so the helper needs no second media stack and no device permission of its own. The media fits the pipe: a sound frame is 1920 bytes, and the video is about 700 kbit/s, far below the line limit of 1 MiB.

## Decision

1. The helper owns the state of the call, the signals, the encryption, the network, and the audio codec. The MIT app owns the microphone, the speaker, the camera, the H.264 codec, and the window. The pipe between them has the new wire version 18.
2. The app and the helper exchange media on that pipe: sound as 16 kHz mono PCM in frames of 60 ms, and pictures as H.264 (constrained baseline, Annex B). Media lines have no answer, and their queues have a limit: when a side is slow, old media goes, and commands and messages still pass.
3. The devices and the codec use GStreamer. So calls need the features `whatsapp-web` and `video`. A build without `video` (the Windows zip) shows no call button, and a call that comes shows a note: answer on the phone.
4. The app has one call at a time over all accounts. A second call shows a note and is not refused, because a refusal also ends it on the phone.
5. No device opens while a call rings. The microphone opens when the call connects. The camera opens only when the user starts a video call, answers with video, or turns the camera on. The settings box opens both for its preview while it shows.
6. A call shows as a bar over the chats, in the whole window, or in a window of its own that floats. The user changes between them. A close of the floating window does not end the call.
7. Settings > Calls has the camera, the microphone, and the speaker. `settings.toml` keeps the names (`call_camera`, `call_microphone`, `call_speaker`). No entry is the default of the OS.
8. A release ships no GPL encoder. x264 is used only when the system has it. The order is OpenH264, x264, VideoToolbox, VA-API.
9. This version has one-to-one calls only: no group call, no screen share, and no recording.

## Consequences

- This is unofficial, as is the rest of the WhatsApp client. A call can fail or stop to work at any time, and calls can change the ban risk.
- On Linux, a call needs plugins of the system: `gst-plugins-good` (camera, sound), `gst-plugins-bad` (H.264 parser, echo removal), and an H.264 encoder and decoder. With a missing plugin, the call window says so.
- The macOS app needs the camera and microphone entitlements and usage texts. Its bundle has no echo removal yet (`webrtcdsp`), so headphones are better there.
- On Wayland, a program cannot keep its window on top. The user can do it in the menu of the window.
- An old helper does not run with a new app, and the reverse: wire version 18.
