# Phase 4: server icons, threads, and forum posts

Back to [[plans/487-discord-live/overview]]

Status: not started. Items 4 and 5 of #487. Commit: `feat(discord): show server icons, threads, and forum posts`.

## Goal

Each Discord row has the picture of its server. Active threads and forum posts are rows of the chat list, with live messages and sends.

## Changes

`crates/thinwire-protocol`:

- `src/discord/api.rs`, `src/discord/twilight.rs`, `src/discord/fake_api.rs`: `GuildSummary` gets the icon hash. `DiscordApi::active_threads` returns the active threads of one server.
- `src/discord/inbox.rs`: add the thread rows to `load_channels`.
- `src/discord/permissions.rs`: the right to write in a thread.
- `src/discord/session.rs`: download the icons, and send `ChatAvatar` for each row of the server.
- `src/discord/gateway.rs`: thread events are `ListChanged` (phase 3).
- `src/discord/install.rs`: add Send Messages in Threads to the invite, as open decision 3 recommends. Do not do this when the owner said no.

`crates/thinwire-core/src/demo.rs`: a Discord thread row in a demo list, only if a snapshot needs it.

Docs in the same commit: `AGENTS.md`, `README.md`, and ADR `0009`.

## Design

**Rows, not topics.** A thread is a row of its own: "#name" becomes the name of the thread, and the second line has the server and the parent channel. Its id has the form of a channel id, `discord:<server>:<thread>`, because Discord gives a thread the same message calls as a channel. So history, sends, edits, unread count, and mute work with no new code. The other choice was the topic model of the core (`has_topics`). It is rejected: a channel has its own messages beside its threads, and that model shows the topic list in the place of the messages. The issue also asks for rows in the chat list.

- A forum channel has no messages, so it is not a row. Its posts are threads and are rows.
- The rights of a thread are those of its parent. Read needs the same bits as a channel. Write needs Send Messages in Threads, not Send Messages. A locked thread is read-only.
- An archived thread is not in the active list. Its row goes at the next list load.
- Show the 50 newest active threads of each server (open decision 4). Discord gives only the private threads that the bot is in.
- A 403 for the threads of one server keeps its channels.

**Icons.** The address is `cdn.discordapp.com/icons/<server>/<hash>.png`, a host that `download.rs` already allows. Each server has one download for each hash in a run, two at a time, made small with `photo_resize::avatar_from_bytes`. A failure keeps the painted picture and does not ask again before the next connection. Send the pictures again after a list load only when the hash changed. A server that removes its icon gets a `ChatAvatar` with no bytes.

## Tests

- One download for a server with three channels, and three `ChatAvatar` events. A new hash downloads again. A removed icon clears the picture. A failed download keeps the rows.
- A thread of a readable parent shows, and one of a hidden parent does not. A forum post shows, and its forum does not. The limit keeps the newest 50.
- Write right: with and without the thread bit, and for a locked thread.
- A live message in a thread counts and notifies as in a channel. A message in a thread that is not in the list yet loads the list one time and then shows.
- An archived thread leaves the list.
- The invite URL has the new number, when decision 3 is yes.

## Verification

- Static: the full gate.
- Runtime: look at each snapshot that changed. A snapshot of another protocol must not change.
- Live check by the user: open a forum post, answer in it, make a new thread in the Discord app, and see its row with the server icon.

## Done means

Items 4 and 5 of #487 are complete with the fake, the gate passes, and one commit exists.
