# Phase 5: custom emoji reactions

Back to [[plans/487-discord-live/overview]]

Status: not started. Item 6 of #487. Commit: `feat(discord): show custom emoji reactions`.

## Goal

A custom emoji reaction shows as its picture under the message. A click adds or removes the same reaction of the bot.

## Changes

`crates/thinwire-protocol`:

- `src/adapter.rs`: `Reaction` gets an optional small image. `emoji` stays the key of the reaction. For a custom emoji it is the Discord form `<:name:id>`, or `<a:name:id>` for an animated one. A function gives the text to show: `:name:` for a custom emoji, and the emoji itself for each other one.
- Each place that makes a `Reaction` (Telegram, the helper wire, the tests, the demo) sets no image. The wire protocol does not change.
- `src/discord/twilight.rs`: do not drop `EmojiReactionType::Custom`. `react` reads the key and sends the custom form.
- `src/discord/session.rs`: download each emoji picture one time in a run, keep 200 at most, and send `MessageReactions` again when a picture is there.
- `src/discord/fake_api.rs`: custom reactions.

`crates/thinwire`:

- `src/app/message_menu.rs`: draw the picture in the chip at the text height, with the count. With no picture, draw the text.
- `src/app/ui.rs`: the accessible name of a bubble uses the text, never the raw key.
- `src/app/emoji_picker.rs`: a custom key never goes into "Recent".

`crates/thinwire-core/src/demo.rs`: one custom reaction in a scenario, for the snapshot.

Docs in the same commit: `AGENTS.md` (Message menu and the emoji picker), `README.md`, and ADR `0009`.

## Design

- The address is `cdn.discordapp.com/emojis/<id>.png`. For an animated emoji, this gives a still picture. Build the address only from the number, never from the name.
- The name comes from another person. Show it as plain text and keep only letters, digits, and "_".
- A bot can add a reaction that is already on the message. A picker for the emoji of a server is not in this phase: it stays with #515.
- Discord can send a custom emoji with no name, when it was deleted. Show `:emoji:`.

## Tests

- A message with one Unicode and one custom reaction gives both, in the order of Discord.
- The picture downloads one time for two messages. A failed download keeps the text. The image arrives in a second `MessageReactions`.
- A click sends the custom form with the right id, for add and for remove. A damaged key sends nothing and gives `CommandFailed`.
- The bubble name and the tooltip have `:name:`. "Recent" does not get the key.
- A test with a Telegram and a WhatsApp reaction shows no change.
- Snapshot of the chip, light and dark.

## Verification

- Static: the full gate. This phase changes a shared type, so the helper tests of `scripts/test-release-features.sh` matter here.
- Runtime: look at the new snapshots, and check that no other reaction snapshot changed.
- Live check by the user, optional: a server emoji on a message, added and removed from thinwire.

## Done means

Item 6 of #487 is complete with the fake, the gate passes, and one commit exists. When phases 1 to 4 are on `main` too, this commit has "Fixes #487".
