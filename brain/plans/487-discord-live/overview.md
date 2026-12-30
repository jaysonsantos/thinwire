# Discord: login screen, invite button, and live messages

Plan for GitHub issue #487. State of the code: `da58b3de` (2026-12-31). The issue text describes `bb4a9a5` (2026-11-06), so this plan checks each claim again.

## Context

The Discord bot inbox (ADR `0009`) is in the OS zips, but a user cannot set it up in the app. The user must put the token in the keychain by hand and restart. A new message shows only when the channel opens again. This plan adds the login screen, then the gateway, then the rest of the issue in its order.

## State now

Done after the issue was written. Do not build these again:

| Item | Where |
| --- | --- |
| Play a received video (item 7) | `995e1258`, `VideoSummary` in `discord/api.rs` |
| Play a real `.gif` file in its row | `2afc7ca0` |
| PNG and APNG stickers | `995e1258`, `StickerSummary::image_url` |
| Edit a message of the bot (#521) | `dd4749f7`, `DiscordApi::edit_message` |
| The bot shows that it types (step 1 of #526) | `dd4749f7`, `DiscordApi::typing` |
| Unlink removes the token from the vault and the keychain | `dd4749f7`, `AdapterCommand::Unlink` in `discord/mod.rs` |
| Users with ids, sent before their messages | `cd1e927b`, `inbox::author`, `Owner::page_rows` |
| Notification level for each chat (#486) | `da58b3de` |

Older parts that stay: the channel list, history and older pages, sends, replies, Unicode reactions, delete, images, and audio. `SecretStore` also has the token slot, the write off the UI thread, and the names of ADR `0014` (`discord.bot_token#n`).

## What is missing

- No token field. `Snapshot::open_login` sets only a status text ("Put the bot token of … in the keychain …, then restart thinwire."), and `ui::account_footnote` says "not ready — no login UI this beat".
- No invite button. `DiscordOAuthInstall::authorize_url` (`discord/install.rs`) has no caller outside its tests.
- No application id, and no check of the Message Content intent.
- No gateway: `twilight-gateway` is not a dependency. Each row is `Arrival::History`, and a test in `discord/inbox.rs` forbids `Arrival::Live`. `unread` is always 0, and `MarkRead` does nothing.
- A change by another person (edit, delete, reaction) shows only after a reload.
- The invite does not ask for Attach Files (permissions are `68672`), and no code checks it before a media send.
- No server icon, no threads or forum posts, and no custom emoji reactions (`message_summary` in `discord/twilight.rs` drops them).

## Scope

In: items 1 to 6 of the issue. Out, each with its own issue:

- #505 (level for each server): possible after phase 2. Phase 1 already reads the application, which has the owner. An application of a team has no single person as owner: #505 must decide that case.
- #526 step 2 (a member types): possible after phase 2. It adds the intent `GUILD_MESSAGE_TYPING` and one gateway event.
- #530 (voice note): needs Attach Files, so it is possible after phase 1.
- #609 (member count) and #610 (names after "@"): not here. #610 needs the privileged Server Members intent.
- #616 (GIF and Lottie stickers): independent of this plan.

## Constraints

- Bot token only. No self-bot, no user token, no OAuth user token, no DMs. No DM intent.
- No token in an `AdapterCommand`, an event, a log line, or `Debug`. No message text in a log line.
- The default build and the default CI stay feature-off. All live code is behind `discord-bot`. The logic and its tests also compile with `cfg(test)`, as today, so `scripts/test.sh` runs them against `FakeDiscordApi`.
- ADR `0010`: the core has no egui, the UI sends intents, and the contract kit stays green.
- ADR `0014`: each account has its own store, adapter, gateway connection, and state.
- A test holds in every feature build (`test_support::show_only`).

## Design

### Token entry and storage

1. "Discord" in Add account, and Link on a Discord row, open the token card. The state is `DiscordScreen` in the core, with the account of the screen (`discord_login_account`), as for the other protocols.
2. The typed text goes to the core as `SecretText`. Save checks its form with the rule that the adapter uses (`authorization_token`). A user token or a `Bearer` value stops there with the refusal text and never leaves the core.
3. Save puts the token in the memory vault of that account, clears the field, and sends the normal `Connect`. The command has no token.
4. When the account reports `Linked`, the core writes the vault to the keychain with `spawn_os_flush`. When Discord refuses the token (401), the core clears the vault slot and flushes, so a refused value does not stay in the keychain. This matters because any other flush of account 0 also writes a changed Discord slot. After a network error the token stays and Try again connects again.
5. A saved token that Discord refuses at a later start only unlinks the row, as today. The saved value stays until the user enters another one or removes it.

Alternatives: a token on the connect command (breaks the rule on secrets), or a write to the keychain before the check (keeps refused values). Both are rejected.

### Application and Message Content

The adapter reads the application with `Client::current_user_application`. The route in twilight 0.18 is `/applications/@me`, not the `/oauth2/applications/@me` of the issue. It gives the application id, the owner, and the flags. The intent is on when `GATEWAY_MESSAGE_CONTENT` or `GATEWAY_MESSAGE_CONTENT_LIMITED` is set.

A new event `AdapterEvent::BotInstall` carries the invite URL and `reads_text`. It has a `protocol` field, so the host maps it to its account.

With the intent off, the account works, but messages of other people have no text. The app shows this as a standing line with the fix, not as a note that goes away after 6 s. The gateway then connects without the `MESSAGE_CONTENT` bit: with the bit, Discord closes the connection with code 4014.

### Gateway task and reconnect

`DiscordApi` gets one more method that opens a feed of plain `GatewayEvent` values. `twilight.rs` stays the only file with twilight types for HTTP, and a new `discord/gateway.rs` has the live feed on `twilight_gateway::Shard`. The fake gives a scripted feed.

- One task for each session reads the feed and sends each event to `Owner` as a `Msg`, with the number of that feed. The owner stays the only holder of state. It ignores an event of an old feed, and each event after a retire, an unlink, or a close.
- The feed opens at the session start, beside the channel list load. The owner holds events until the list is there. So a message between the list and the connection is not lost.
- The `Shard` does heartbeat, resume, and back-off by itself. Its wait doubles up to 255 s. That is too long after a laptop wakes, so the feed makes the shard again with the saved session when the wait would be more than 32 s.
- After a resume, Discord sends the missed events again. After a new session (a second READY), events are lost. The owner then loads the channel list again and catches up (see "Unread count").
- Close codes: 4004 (bad token) goes to the existing step `settle_unauthorized`, so the session ends one time, also when HTTP reports 401 too. 4014 with the content bit opens the feed one more time without the bit. Each other fatal code ends the feed, keeps the account linked, and shows an error status. There is no automatic retry after a fatal code: Discord allows 1000 new sessions a day and resets the token of a bot that goes over it.
- While the feed is down, the account stays `Linked`, because HTTP still works. After 5 s the row status is `Connecting`. `Linking` is wrong here: it stops Send and Open.
- Retire, disconnect, unlink, and shutdown stop the task. The task sends a normal close and waits 1 s at most. The owner does not wait for it.

Alternatives: polling with HTTP (rate limits, and more than 2 s for many channels), a gateway outside of the session (a second owner of state), and a helper process (no license reason: twilight is ISC). All are rejected.

### Gateway events to adapter events

| Gateway | Adapter |
| --- | --- |
| `MESSAGE_CREATE` | `User`, then `MessageReceived` with `Arrival::Live`, then `ConversationUpsert` with preview, time, and count |
| `MESSAGE_UPDATE` | `MessageBody` and `MessageEdited`, only when `edited_timestamp` is set |
| `MESSAGE_DELETE`, `MESSAGE_DELETE_BULK` | `MessagesRemoved`, then the row with its new count and preview |
| `MESSAGE_REACTION_*` | one HTTP read of that message, then `MessageReactions` |
| `CHANNEL_*`, `GUILD_*`, role changes | one channel list load, after a short wait that joins many events |
| `THREAD_*` (phase 4) | one channel list load, as above |

Rules that a reader must know:

- An own send comes two times: as the HTTP answer and as `MESSAGE_CREATE`. While a send of that channel is in flight, the owner holds own gateway messages. The HTTP answer then replaces the pending row, and the owner drops the held copy with the same id. A held message with another id goes out. That is a later file message, or a send from another program with the same bot.
- The same message id is live one time only.
- Discord sends `MESSAGE_UPDATE` also when it adds a link embed. That is not an edit. The core marks a row as edited on each `MessageBody`, so such an update must not send one.
- A reaction event has no count. A change of local counts can count an own reaction two times, because the app also reads the message after its own reaction. One read of the message always gives the right value.

### Local unread count

Discord gives a bot no read state. For each channel, the owner keeps a read mark (a message id) and the ids of unread messages of other people. It lives in the state that a reconnect hands over (`Carried`).

- At the first list of a run, the read mark is the newest message: old messages are not unread.
- A live message of another person is unread, unless its channel is the viewed chat (`ViewChat`). The core sends `ViewChat` with no chat when the window has no focus.
- `ViewChat` of the channel, `OpenChat` of the viewed channel, and `MarkRead` clear the count. A delete removes its id.
- Catch-up after a new gateway session: a channel with a newer `last_message_id` loads one page and counts the messages after the mark, 50 at most. They come as `History`, so they do not notify.
- A list reload keeps the count and the preview of each row, as the Slack session does.

## Risks

- **Notification noise.** Phase 2 makes every channel of every server notify. See open decision 1.
- **Holes in a thread.** `history_done` removes each earlier row that is not in the new page. With live rows, that can cut rows between an older page and the new page. Phase 2 changes the rule: remove only ids that are not older than the oldest id of the new page.
- **Logs.** `Display` and `Debug` of the twilight receive error contain the full event, with message text. Log only the kind of the error. The app log filter also drops the `twilight` targets.
- **Size of `session.rs`** (2464 lines). New state logic goes in `discord/live.rs` as plain functions with their own tests. The owner only calls it.
- **Existing race tests** of the session. The feed must be optional in the fake, so each old test runs with no change.
- **More than 100 servers.** Discord must approve the Message Content intent. The code reads both flags, so it needs no change.
- **TLS and size.** `twilight-gateway` with `default-features = false` and `rustls-platform-verifier` compiles (checked in a scratch crate). It needs no zstd, and `TwilightApi::new` already installs the `ring` provider that it uses. `tokio-websockets` is already in `Cargo.lock`.

## Phases

| Phase | Items of #487 | Status |
| --- | --- | --- |
| 1. [[plans/487-discord-live/phase-1-login-screen]] | 1 and 3 | not started |
| 2. [[plans/487-discord-live/phase-2-live-messages]] | 2: new messages, unread count, reconnect | not started |
| 3. [[plans/487-discord-live/phase-3-live-changes]] | 2: edits, deletes, reactions, channel changes | not started |
| 4. [[plans/487-discord-live/phase-4-icons-and-threads]] | 4 and 5 | not started |
| 5. [[plans/487-discord-live/phase-5-custom-emoji-reactions]] | 6 | not started |

Phase 2 needs phase 1 (the content flag). Phase 3 needs phase 2. Phase 4 needs phase 3 (the list reload on an event). Phase 5 needs only phase 1 in practice and can move. Each phase is one commit with "Refs #487". The commit of the last phase has "Fixes #487".

The project plan skill prefers 8 to 10 small phases. The order asked for a few larger ones, because each full gate is slow.

## Open decisions for the owner

No phase waits for these. Each phase uses the recommendation until the owner says something else.

1. **Do all channels notify after phase 2?** Recommendation: yes, "All messages" as for every protocol, and do #505 directly after phase 2. The other choice is no notification for Discord until #505.
2. **Does the unread count stay after a restart?** Recommendation: no, it is for one run, as for Slack and Signal. A saved read mark needs a new file with ids of channels.
3. **Does the invite ask for "Send Messages in Threads" (phase 4)?** Recommendation: yes. The permissions then go from `101440` to `274878008384`. Most servers give this right to everyone, so an installed bot can usually write in threads with no new invite. Without the right, the thread is read-only.
4. **How many threads show in the chat list (phase 4)?** Recommendation: the 50 newest active threads of each server that the bot can read. The other choice is all active threads.

## Parts that need the user

- **A live bot.** No agent uses a real token. After phases 1, 2, and 4, the user does the live check of that phase file with an own bot and an own test server.
- **The Developer Portal.** Only the user can make the application and turn on the Message Content intent.
- **`.github/workflows/`: no change in any phase.** `os-zips.yml` and the job `release-features` already build `discord-bot`, and the gateway is part of that feature. If a phase finds that it needs a workflow change, it stops and says so: that push needs the owner.

## Applicable skills

`execute` (work, gate, commit) and `jayson-rust-conventions`. Load `jayson-code-conventions` first.

## Verification

Each phase runs the full gate of the `execute` skill: `scripts/lint.sh`, `scripts/test.sh`, `scripts/test-release-features.sh`, and the UI snapshots. "Done when" of the issue is true after phase 2 and its live check: a new user adds a bot with no keychain tool and no restart, and a new message shows in less than 2 s and notifies.
