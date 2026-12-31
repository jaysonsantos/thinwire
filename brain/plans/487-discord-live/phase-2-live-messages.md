# Phase 2: gateway, live messages, and unread count

Back to [[plans/487-discord-live/overview]]

Status: not started. Item 2 of #487, first part. Commit: `feat(discord): show and notify new messages live`.

## Goal

A new message in a channel shows at once, counts as unread, and notifies. The connection repairs itself. A revoked token ends the session one time.

## Changes

`crates/thinwire-protocol`:

- `Cargo.toml`, `Cargo.lock`: `twilight-gateway` 0.18, optional, in `discord-bot`, with `default-features = false` and `rustls-platform-verifier`.
- `src/discord/api.rs`: `GatewayEvent`, the feed type, and `DiscordApi::open_gateway`. The default of the method is no feed, so each old test runs as before.
- New `src/discord/gateway.rs` (feature only): the live feed on `Shard`, the change from twilight events to `GatewayEvent`, the close codes, and the 32 s limit of the back-off. It uses `message_summary` of `twilight.rs`, so a live message and a history message have the same content.
- New `src/discord/live.rs`: the state of the channels, with no I/O. Read mark, unread ids, newest message, held own messages, and the check for a repeated id.
- `src/discord/session.rs`: open, read, and stop the feed. Handle its events. Keep the count and the preview over a list reload. Catch up after a new gateway session. Change the rule for removed rows in `history_done`. Put the new state in `Carried`.
- `src/discord/mod.rs`: send each `ViewChat` to the session, not only while it ends. `MarkRead` clears the count. Correct the texts that say "No gateway yet".
- `src/discord/inbox.rs`: `conversation()` takes the count. Replace the test that forbids `Arrival::Live`: a history row stays `History`, and a gateway row is `Live`.
- `src/discord/install.rs`: the live feed uses the intents `GUILDS`, `GUILD_MESSAGES`, and `MESSAGE_CONTENT` (only with the content flag). Keep the compile-time check against DM intents.
- `src/discord/fake_api.rs`: a scripted feed. A test sends events, ends the feed with a close reason, and reads which intents each open asked for.

`crates/thinwire`: `src/main.rs`, the log filter also drops targets that start with `twilight`.

Docs in the same commit: `AGENTS.md`, the notification table and the Discord part of `README.md`, `ROADMAP.md`, and ADR `0009`.

## Data structures

- `GatewayEvent { Ready, Resumed, Message { channel_id, message }, Down, Closed(GatewayEnd) }`
- `GatewayEnd { Unauthorized, IntentRefused, Fatal }`
- `ChannelLive { read_mark, newest, unread: BTreeSet<u64> }`

Phase 3 adds more `GatewayEvent` values. Do not add them now.

## Behavior to keep in mind

The overview has the rules: "Gateway task and reconnect", "Gateway events to adapter events", and "Local unread count". Also:

- `User` goes before the first message of that person (contract rule 11).
- For a message that must notify, its chat row must be in the core. A message of an unknown channel starts one list reload, waits for it, and then goes out. When the channel is still unknown, drop the message.
- Hold at most 1000 events while the list loads. Past that, drop them and catch up as after a new gateway session.
- An own message is never unread.

## Tests

With the fake feed, and paused tokio time where a wait is part of the test:

- A message in another channel: `User`, `Live` row, count 1. In the viewed channel: count 0. After `ViewChat` with no chat: count 1 again for the next message.
- `ViewChat` and `MarkRead` clear the count. A list reload keeps count and preview.
- The same id two times gives one live row. A message that came before the list is not lost.
- An own send gives one row, with the gateway event before and after the HTTP answer. A send of 11 files shows both messages one time.
- A second `Ready` loads the list again and counts the missed messages with no live row. `Resumed` does not load.
- `Unauthorized` from the feed and a 401 from HTTP together give one `Unlinked`. A send in flight still gets its one answer.
- `IntentRefused` opens one more feed without the content bit, and not a third. `Fatal` keeps the account linked and opens no feed.
- No event of a feed follows a disconnect, an unlink, a reconnect, or a shutdown.
- An older page, some live rows, and a reload leave no hole in the thread.
- `live.rs` has plain unit tests for its rules.
- The contract kit runs with live events in the stream.
- Core: a live Discord message notifies, a muted channel does not, and a history page does not.
- `gateway.rs` (feature tests): the close code table, the intents, and a deserialize error whose log line has no event text.
- `sources_do_not_automate_a_user_account` also reads the two new files.

## Verification

- Static: the full gate.
- Runtime: run the new session tests 20 times, to find an order that is not stable. Check with `cargo tree` that the default build has no `twilight-gateway`.
- Live check by the user: send from the Discord app and see the message in less than 2 s, with a notification. Turn the network off for one minute and on again. Let the computer sleep for an hour. Reset the token in the Developer Portal and see one "unlinked" note.

## Done means

The second "Done when" line of #487 is true with the fake, the gate passes, and one commit exists. #505 and step 2 of #526 are now possible.
