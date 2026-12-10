# 0017: The command line and MCP use the window

**Status:** accepted (2026-12-10)

**Date:** 2026-12-10

**Refs:** ADR [0016](0016-local-control-endpoint.md)

## Context

ADR 0016 left one point open: a request that clicks or types in the window. That is automation of a personal account, so the owner decides it. On 2026-12-10 the owner asked for it: "the cli and mcp can take screenshots but they should also be able to control the ui, which can be useful for tests as well".

egui gives two hooks for a plugin (`egui::Plugin`). The output hook gets the AccessKit tree of each frame. The input hook adds events to the input of the next frame. So a request can find a widget by its name and act on it through the normal input path of the window, as a person does.

## Decision

1. Five new requests use the window: `ui_tree`, `ui_click`, `ui_type`, `ui_key`, and `ui_scroll`. They are on the endpoint of ADR 0016, with the same socket, framing, and `CONTROL_VERSION`. A new request needs no new version: an older app answers it with `bad_request`, and an older client never sends it.
2. A second switch permits them: Settings > Local control > "Let the CLI and MCP use the window" (`local_control_ui` in `settings.toml`, default off). It acts only with the first switch on. No request turns it on. While it is off, a window request gets the error `window_off`. The first switch keeps its old meaning, so a user who permitted reads does not permit clicks.
3. `ui_tree` gives the widgets of the newest AccessKit tree that have a name or take an action, in reading order: the id, the role, the name, the value, the place and the size in points, the focus, and the actions. A label of egui has its text in the value, so the text of a label is its name.
4. A request names its widget with an `id` from the tree, or with an exact `name` and an `index` among the widgets with that name. The plugin finds the widget in the tree of the frame before. A widget that is not there gets `not_found`: no click goes to an empty place.
5. `ui_click` with the primary button sends the AccessKit `Click` action when the widget takes it. Else it, and the secondary and double clicks, move the pointer to the middle of the widget and press there. The message menu (secondary click) and a reply (double click) need that pointer path.
6. `ui_type` gives a named widget the AccessKit `Focus` in one frame, then the text as an `Event::Text` in the next frame. `ui_key` presses and releases one key of `egui::Key::from_name`, with the modifiers `ctrl`, `shift`, `alt`, and `command`. `ui_scroll` moves the pointer to the widget, or to the middle of the window, and sends a mouse wheel event in points.
7. The reply `done` goes after the frame that took the last event. A request that gets no frame in 3 s ends with `timeout`, as a picture request does.
8. The plugin turns AccessKit on with the first window request. It never turns it off: eframe owns that for a screen reader.
9. The command line has `thinwire ui tree|click|type|key|scroll`. The MCP server has the tools `thinwire_ui_tree`, `thinwire_ui_click`, `thinwire_ui_type`, `thinwire_ui_key`, and `thinwire_ui_scroll`. Each tool that acts has `readOnlyHint: false` and `destructiveHint: true`.
10. The core stays free of egui. `thinwire_core::control` has only the wire types and the switch checks. The app answers a window request in `app::control` and `app::ui_control`.

## Consequences

- With both switches on, each program that runs as the user can send messages as the user. A click or Enter can open a chat, mark it as read, or send a message. The Settings text says so.
- A program that acts on WhatsApp, Signal, or Telegram through the window acts as the user does. The ToS risk is the same as for a person who uses the window, but a program can act faster and more often. The tool descriptions tell an agent to act only for what the user asked.
- `Debug` of a window request and of the tree reply shows no name and no typed text. No log line has them.
- A test can drive a test instance of the app: start it with its own `XDG_DATA_HOME`, `XDG_CONFIG_HOME`, and `THINWIRE_KEYRING=memory`, and give each command `--instance`. Never drive the app of the user from a test.
- The AccessKit tree costs some time in each frame after the first window request, until the app stops.
