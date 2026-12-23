# thinwire in Blood

A second implementation of [thinwire](../README.md), written in [Blood](https://github.com/anomalyco/blood) 0.0.19
with the GUI system of Blood (`pkg/ui`). Linux only. The Rust program is the contract: same features, same words
on the screen, same rules. It is a separate program: its data folder and its keychain name are `thinwire-blood`,
and it never opens a session of the Rust program.

## Build

You need the Blood compiler in `~/.blood`, `clang`, `lld`, `git`, `curl`, `unzip`, and the development files of
libcurl, libsecret, GLib, GStreamer (with `gstreamer-app`), Pango, Cairo, FreeType, HarfBuzz, and Wayland or X11.

    blood/scripts/setup.sh        # one time: pkg/ and .deps/, each at a pinned version
    blood/scripts/build.sh        # blood/build/thinwire, `--dev` for a fast build

The program reads its fonts and pictures from the folder `assets` beside it, or from `THINWIRE_ASSETS`.

## Run

    blood/build/thinwire                      # the app
    blood/build/thinwire --demo showcase      # the window with invented data and no account
    blood/build/thinwire --help               # the command line client and the MCP server of the app that runs

| Protocol | It also needs |
| --- | --- |
| Telegram | TDLib: `libtdjson.so` in the folder of the program, in `/usr/lib/thinwire`, in the system, or in `THINWIRE_TDJSON`. The `api_id` and `api_hash` come from the keychain (Advanced in the sign-in) or from `scripts/credentials.sh` before the build |
| WhatsApp, Signal | `thinwire-whatsapp-helper` and `thinwire-signal-helper` of `../crates`, with wire protocol 17, in the same folders or in `THINWIRE_HELPER_DIR`. They are separate AGPL-3.0-only programs, and this program only talks to them through a pipe |
| Discord | The bot token in the keychain: `discord.bot_token` |
| Slack | The keys of a Slack app in the keychain, or from `scripts/credentials.sh` before the build |

[host/README.md](host/README.md) has every environment variable.

### Secrets of the Rust app

With no entry of its own, this program reads these entries of the Rust app (keychain service `thinwire`): the
Telegram `api_id` and `api_hash`, the Discord bot token, and the keys and tokens of the Slack app. It never changes
or removes them. An unlink here holds here only: it leaves an empty entry in `thinwire-blood`, and then the entry of
the Rust app does not count. To use the account again, put the token in with
`secret-tool store --label=Thinwire service thinwire-blood username discord.bot_token`.

- An official Rust build has its Telegram keys in the program and not in the keychain, so there is nothing to read.
- Sign in to Telegram, WhatsApp, and Signal again: a session belongs to one program at a time. This program is one
  more device of the account.
- Do not run both programs with one Slack app: Slack sends each event to one of them only.

## Risk notice

1. WhatsApp (unofficial Web/linked-device) and Discord (user-account / self-bot) can get the user’s personal account banned or terminated. License-clean crates do not grant Meta or Discord permission.
2. Do not call WhatsApp or Discord “reliable.” Unofficial WhatsApp clients and Discord user-account / self-bot paths can break or violate ToS.
3. “Fast and reliable” applies only to Telegram via official TDLib and Slack via official OAuth (workspace app, not a personal desktop clone). WhatsApp is experimental and Discord is bot/OAuth inbox only. The app must not market them as production messaging.

## Checks

    blood/scripts/check.sh            # check, lint, and test of every package, then three random walks
    blood/scripts/host-checks.sh      # the C code under the sanitizers, with a stand-in desktop on a private D-Bus

- Pure rules have property tests. The orders of steps that can go wrong (login, paging, sends, helper restarts)
  have models with `pkg/verify`, and random walks compare them with the code.
- `thinwire --walk SEED STEPS all show` clicks, types, scrolls, and resizes at random in every demo scenario with no
  screen. It fails on a trap and on a part with no real place, and `show` prints each step.
- `thinwire --shot link_preview dark 1100 720 out.png` makes the picture of a scenario, to compare it with
  `../crates/thinwire/tests/snapshots/`.
- `scripts/fake-helper/` has a WhatsApp helper with invented data and no network. Use folders of your own:

      XDG_DATA_HOME=$d/data XDG_CONFIG_HOME=$d/config XDG_CACHE_HOME=$d/cache THINWIRE_KEYRING=memory \
          THINWIRE_HELPER_DIR=blood/scripts/fake-helper blood/build/thinwire

## What the Rust app has and this one has not

- Screen reader support: the Linux port of Blood's GUI has no AT-SPI bridge. The names of the parts exist, and
  the control endpoint (`thinwire ui tree`) gives them.
- An input method (CJK and the like) on Wayland, horizontal scroll, and drop of files on the window.
- On Wayland, a click on a notification opens the chat but does not raise the window.
- The settings portal and the network watch do not start again after the session bus restarts.
- Discord sends a photo in its own size. Slack uses one socket for all of its events.
- `mailto:` links in Telegram messages do not open.
