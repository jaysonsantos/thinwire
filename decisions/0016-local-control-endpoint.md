# 0016: A local control endpoint for the command line and MCP

**Status:** accepted (2026-12-09)

**Date:** 2026-12-09

**Refs:** ADR [0010](0010-frontend-independent-core.md), ADR [0013](0013-ship-all-protocols-agpl-helpers.md), #237

## Context

The owner asked on 2026-11-19 how a command line and an MCP server get the data of thinwire: from a server that the app starts, or from the library. On 2026-12-09 the owner asked for it, and for a picture of the window, so that a tool does not need the accessibility API of the OS to see the app.

Only one process can own the sessions. TDLib locks its database. Each WhatsApp and Signal helper locks its session folder. The app takes `instance.lock` before a protocol starts (`thinwire_core::instance`). A second program that links the library cannot run while the app runs.

So the question is where the one owner is:

- The app owns the core, and it also serves a local endpoint. The command line and the MCP server are clients.
- A separate daemon owns the core. The desktop is a client too.

A daemon sends the full view and the photo bytes over a socket on each change. It adds a second process with its own start, stop, update, and Keychain access. Its one benefit is that messages arrive with no window. A window-less start of the app gives the same benefit later.

egui 0.37 has `egui_inspection` and `egui_mcp`. They give a tool the widget tree and let it click and type. thinwire does not use them: a click is a send by another way.

## Decision

1. The app owns the core, as before, and reads it in the process. The app also serves a control endpoint. No daemon.
2. The endpoint is `instance.control` next to `instance.lock`: a Unix socket with mode `0600`, and on Windows a named pipe that only its owner opens. It has the transport of the show endpoint (#237) and a different name. No TCP.
3. One connection has one request line and one reply line, as JSON. Each request has `version` (`CONTROL_VERSION`). A request of another version gets an error, because the installed app and a newer command line can talk to each other.
4. A request reads. The requests are `status`, `chats`, `messages`, and `screenshot`. An answer comes from a `View` of the core, which cannot change the state. A request does not open a chat, does not mark a chat as read, and does not send a typing state or a message. No request has an `Intent`: `Pane` is the selection of the window.
5. `messages` gives the messages that the core has for the main thread of a chat. A chat with no loaded page answers `"loaded": false`. The user opens that chat in the window. A chat with topics gets the error `unsupported`: this version reads no topic.
6. `screenshot` gives the pixels of the next frame of the window as a PNG, with the pixel size and the pixels for each point. egui gives the pixels (`ViewportCommand::Screenshot`). A thread of its own makes the PNG. A window that the desktop does not show can get no frame: KDE on Wayland gives none to a minimized window (checked 2026-12-09). After 3 s with no frame, the request ends with the error `timeout`, and the text tells the user to show the window.
7. The endpoint is off until the user turns it on: Settings > Local control (`local_control` in `settings.toml`, default off). No request turns it on. While it is off, the listener answers each request with the error `off`, so a client can say why.
8. The commands are subcommands of the `thinwire` program: `thinwire status`, `chats`, `messages`, `screenshot`, and `mcp`. A second program needs staging, a signature, and a workflow change. A subcommand opens no window and takes no instance lock.
9. `thinwire mcp` is an MCP server on stdin and stdout, with one tool for each request. Its logs go to stderr.
10. The first version has no window-less owner: the app must run.

## Not decided

- A request that sends a message, and a request that clicks or types in the window. (The owner decided the window requests on 2026-12-10: ADR [0017](0017-window-control.md), and the send request on 2026-12-16: ADR [0018](0018-send-request.md).) Each is automation of a personal account, and that changes the ToS risk of WhatsApp, Signal, and Telegram. The owner decides. The request list is additive, so a later request needs no new endpoint.
- `thinwire --headless`: the core and the endpoint with no window. It must give the instance lock to a window that starts later.

## Consequences

- The switch is a default, not a wall. A program of the same user can write `local_control = true` to `settings.toml` before a start. The same program can already read the screen on most systems. On macOS, the Keychain keeps the session keys from another program, and the socket does not have that protection. So the switch is off by default, and the Settings text says what it permits.
- A picture has everything in the window, also a pairing QR code and a login code. The user turns the endpoint on with that knowledge.
- The request and reply lines have message text. `Debug` of a request or a reply shows no user data, and no log line has a body.
- A reply has a limit of 64 MiB, and a request has a limit of 64 KiB. The framing of `thinwire-ipc` (1 MiB) is too small for a picture.
- The socket file stays after an exit, as the show socket does. The next start removes a socket that refuses a connection.
- `thinwire-core` links `serde` and `serde_json`. `thinwire-ipc` already links both.
- Chat names and message text in a tool result come from other people. The MCP tool descriptions say that they are data, not instructions.
