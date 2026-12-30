# Phase 3: live edits, deletes, reactions, and channel changes

Back to [[plans/487-discord-live/overview]]

Status: not started. Item 2 of #487, second part. Commit: `feat(discord): show edits, deletes, and reactions live`.

## Goal

A change that another person makes shows without a reload. A server that adds the bot appears in the chat list by itself, so the user does not need "Check again" after the invite.

## Changes

`crates/thinwire-protocol`:

- `src/discord/install.rs`: add the intent `GUILD_MESSAGE_REACTIONS`.
- `src/discord/api.rs`, `src/discord/gateway.rs`, `src/discord/fake_api.rs`: the new `GatewayEvent` values.
- `src/discord/live.rs`: remove a message from the count. Find the new preview after a delete of the newest message.
- `src/discord/session.rs`: handle the events. Join reaction reads and list reloads.
- `src/discord/mod.rs`: remove comments that say an edit or a typing state "needs the gateway (#487)" where that is not true any more. Typing of a member stays with #526.

Docs in the same commit: `AGENTS.md` (the lines about edits and reactions of Discord), `README.md`, and ADR `0009`.

## Data structures

- `GatewayEvent::Updated { channel_id, message }`
- `GatewayEvent::Deleted { channel_id, ids }`, for one and for many
- `GatewayEvent::ReactionsChanged { channel_id, message_id }`
- `GatewayEvent::ListChanged`, for a channel, server, or role change

## Behavior to keep in mind

- **Edit.** Send `MessageBody` and `MessageEdited` only for a message with `edited_timestamp`. When the edited message has no text, do not put a media label over a row that already shows its picture. When it is the newest message, its preview changes too. An own edit from this app comes back as an event: the same values again change nothing.
- **Delete.** Send `MessagesRemoved` for each id. The core ignores an id that it does not have. Remove the ids from the history list of the channel and from the count. When the newest message goes, load a new preview of that channel.
- **Reaction.** Read the message one time, 500 ms after the last reaction event of that message, and only for a message in a history page of this run. The existing read after an own reaction uses the same path, so two reads do not cross. A rate limit drops the read: the next event reads again.
- **List change.** Wait 1 s after the last such event, then use the existing reload. At a connection, Discord sends one server event for each server: these do not start a reload. A server that is only unavailable (an outage) keeps its rows.
- A lost role can hide channels. Discord sends the change of the own member also without the Server Members intent. Handle it as a list change when it comes.

## Tests

With the fake feed and paused time:

- An edit changes the text and shows "edited". A link embed update changes neither. An edit of a message that is not loaded adds no row.
- A delete removes the row, lowers the count of an unread message, and gives the next preview. A bulk delete does this for each id.
- Ten reaction events in a burst give one read. The counts of an own reaction are right when its event comes before and after the HTTP answer.
- A new server gives one reload and its channels. The server events of a connection give none. An unavailable server keeps its rows. A removed server loses its rows.
- A closed session makes no read and no reload.
- The contract kit runs with these events in the stream.

## Verification

- Static: the full gate.
- Runtime: run the new session tests 20 times.
- Live check by the user, optional: edit, delete, and react from the Discord app. Invite the bot to a second server while thinwire runs.

## Done means

Item 2 of #487 is complete with the fake, the gate passes, and one commit exists.
