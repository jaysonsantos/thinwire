# Phase 1: login screen and invite button

Back to [[plans/487-discord-live/overview]]

Status: not started. Items 1 and 3 of #487. Commit: `feat(discord): add a bot in the app and invite it to a server`.

## Goal

A user enters a bot token in the app, connects with no restart, and opens the invite page of the bot. The app says when the Message Content intent is off. The invite asks for Attach Files, and a media send checks it.

## Changes

`crates/thinwire-protocol`:

- `src/discord/token.rs`, `src/discord/mod.rs`, `src/lib.rs`: export one check of a typed token for the core. It uses `authorization_token` and gives a plain reason: empty, or not a bot token. No reason has the value.
- `src/discord/api.rs`, `src/discord/twilight.rs`, `src/discord/fake_api.rs`: `DiscordApi::application`, which returns `ApplicationSummary`. The fake can set each field and an error.
- `src/discord/session.rs`: read the application at each list load and send `BotInstall` after `Linked`. A failure of this call that is not a 401 does not stop the list.
- `src/discord/install.rs`: add Attach Files to `INBOX_PERMISSION_BITS` (`68672` becomes `101440`). Change its test.
- `src/discord/permissions.rs`, `src/discord/inbox.rs`, `src/discord/session.rs`: a `can_attach` check, kept in `ChannelAccess`. A media send with no right gets `SendRejected` and the note "The bot does not have Attach Files in that channel. Invite the bot again." No file is read.
- `src/discord/api.rs`: the text of the 401 error tells the user to enter a new bot token, not to edit the keychain. A test there looks for `discord.bot_token`: change it.
- `src/adapter.rs`: `AdapterEvent::BotInstall`, in each match that lists events by protocol.

`crates/thinwire-core`:

- `src/intent.rs`: `DiscordIntent` gets `SetToken(SecretText)`, `Submit`, `Cancel`, `OpenInvite(ProtocolId)`, `CheckAgain`, and `Done`.
- `src/state.rs`: the screen state, its account, and its busy and error state. `open_login`, `login_open`, `end_login_of`, `center_view`, and the Enter and Esc keys know it. Remove the status text about the keychain. Drop the invite data when the session ends.
- `src/core.rs`: the token goes to the store of the right account (`store_of`). Flush on `Linked`, clear on a refused token (overview, "Token entry and storage"). The current `DiscordIntent::Connect` always uses account 0: use the account of the screen, or remove it.
- `src/demo.rs`: a scenario for each of the two cards, with invented data.

`crates/thinwire`:

- New `src/app/discord_login.rs`: the two cards. Compile it with `any(test, feature = "discord-bot")`, because the snapshot job has no protocol feature.
- `src/app/ui.rs`: draw the card in the center, remove Discord from `account_footnote`, and show the standing line for an account that cannot read text.
- `src/app/unlink.rs`: "Invite the bot…" in the menu of a linked Discord account. It opens the second card again.

Docs in the same commit: `AGENTS.md`, the Discord part of `README.md`, `ROADMAP.md`, and an "Update" section in ADR `0009`.

## The cards

1. Token: a masked field with the accessible name "Discord bot token", the text "Bot token only. No user token.", a link to the Developer Portal, the line to turn on the Message Content intent, Save, and Cancel. When the keychain does not save (`Persistence`), a line says how long the token stays.
2. Invite: "Invite the bot" opens the URL through `links::open_url`. "Copy link" copies it. With the intent off, a warning tells where to turn it on. "Check again" loads the application and the channel list again. "Done" closes the card. An empty channel list is not an error: the bot is in no server yet.

## Data structures

- `ApplicationSummary { id, owner_id: Option<u64>, reads_text: bool }`
- `AdapterEvent::BotInstall { protocol, invite_url, reads_text }`
- `DiscordScreen { Hidden, Token, Invite }`

## Tests

- Adapter, with `FakeDiscordApi`: `BotInstall` has the invite URL and the flag, for each of the two content flags and for none. An application error keeps the list. A media send with no Attach Files is refused with no upload.
- Core: Save puts the token in the store of the right account and queues `Connect`. A user token and a `Bearer` value queue nothing. `Linked` flushes the store. A 401 clears the slot. A network error keeps it. Cancel clears the field. A second account does not change account 0.
- Core: `Debug` of the intents, the state, and the event has no token.
- UI: the field is masked and has its AccessKit name. Enter saves and Esc cancels. "Invite the bot" opens the expected URL.
- Existing tests that check the old text ("no login UI", "restart thinwire") change with it.
- Snapshots of both cards, light and dark.

## Verification

- Static: the full gate.
- Runtime: a test instance with its own data folders and `THINWIRE_KEYRING=memory` opens the card from Add account, and a value with the `Bearer` prefix is refused. Look at the snapshots.
- Live check by the user: enter the token of a test bot, invite it, choose "Check again", see the channels, restart, and see them again with no login. Turn the intent off and see the warning.

## Done means

The first "Done when" line of #487 is true with the fake, the gate passes, and one commit exists. #530 has its permission.
