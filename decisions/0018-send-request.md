# 0018: The command line and MCP send messages

**Status:** accepted (2026-12-16)

**Date:** 2026-12-16

**Refs:** ADR [0016](0016-local-control-endpoint.md), ADR [0017](0017-window-control.md)

## Context

ADR 0016 left a request that sends a message to the owner. ADR 0017 added the window requests, so a program can send with a click or Enter. That way needs an open chat, changes what the window shows, and marks the chat as read. On 2026-12-16 the owner asked that the command line and MCP send messages.

## Decision

1. One new request, `send`, with an account key, a chat id, and a text. It is on the endpoint of ADR 0016. It needs no new `CONTROL_VERSION`.
2. A third switch permits it: Settings > Local control > "Let the CLI and MCP send messages" (`local_control_send` in `settings.toml`, default off). It acts only with the first switch on. The window switch does not permit it, and it does not permit the window requests. While it is off, the error is `send_off`.
3. The core sends the text itself (`Core::control_send`). It opens no chat, moves no pane, changes no draft, marks nothing as read, and sends no typing state.
4. It refuses what the window refuses: an account that cannot send text, a read-only chat, and a chat with a send that is still on its way. A chat with topics gets `unsupported`, as for `messages`. The chat must be in the chat list.
5. The reply is `done` when the account takes the message, and `not_sent` when it refuses it. With no answer in the time limit of the endpoint (10 s), or when the session ends, the reply is `timeout`, and its text says that the message can still go out. A program then reads the chat before it sends again.
6. The window shows no error block when the account refuses the send of a program, or gives no answer. The program gets the answer. A Telegram message that the server refuses after the account took it acts as each refused message does: the program already has `done`, so the row shows as not sent, the window shows its error block, and the text goes into an empty compose field or draft of that chat.
7. The command line has `thinwire send <text> --account <key> --chat <id>`. The MCP server has the tool `thinwire_send`, with `destructiveHint: true`.
8. This version sends text only: no file, no reply, and no topic.

## Consequences

- With this switch on, each program that runs as the user can send messages as the user to any chat of the list, with no question in the window. The Settings text says so.
- A program can send faster and more often than a person. That changes the ToS risk of WhatsApp, Signal, and Telegram. There is no rate limit in thinwire, but one chat has at most one send on its way. The tool description tells an agent to send only what the user asked.
- A message can have text from a chat that another person wrote. An agent with this tool can be told by such text to send something. The tool descriptions say that chat text is data, not instructions, and the switch is off by default.
- `Debug` of a request shows no text, and no log line has it.
