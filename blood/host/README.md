# host

The outside world of the Blood app. It runs every `tw.Effect`, and it has the desktop services: notifications,
the settings portal, file dialogs, the instance lock, and media players. It is the only package with C code.

## Use it

    // package.blood of the program
    deps: [Dep { name: "host", allow_ffi: true }]
    ffi: Ffi {}

    provide { host.Native } {
        let h = host.Host.open(host.Options {})?          // folders, threads
        if !(h.lock() is .Taken) { .. host.ask_show(h.folders().data) .. }
        h.serve_show()
        h.start(account)                                  // -> HostEvent.Start
        // the window loop watches h.fd()
        while h.next() is .Some(packet) {
            match packet {
                .Account { account, event } => { adapter.wake(event, host.wall_ms(), mut out) }
                .App(event) => { .. }                     // answers to run_app
                .Desktop(event) => { .. }
            }
        }
        for effect in out.take_effects() { h.run(account, effect.clone()) }
        h.close()                                         // 5 seconds at most
    }

Functions that call it have `needs { host.Native }`. A `Host` belongs to one thread.

| For | Functions |
| --- | --- |
| Queue | `open`, `close`, `fd`, `wait`, `next` |
| Accounts | `start`, `stop`, `run`, `run_app`, `folders`, `account_folders` |
| One app at a time | `lock`, `serve_show`, `serve_control`, `reply`, `mark_closing`, `ask_show`, `ask_control` |
| Desktop | `watch_desktop`, `notify`, `update_notification`, `dismiss`, `badge`, `pick_media`, `pick_save`, `open_url`, `open_file`, `copy_file`, `read_clipboard` |
| Players | `play`, `pause`, `resume`, `seek`, `set_rate`, `set_volume`, `stop_player`, `progress`, `frame` |
| Clocks | `wall_ms`, `mono_ms` |

`blood map --sig --docs host` lists them all.

## Rules

- One queue holds everything in the order it happened. It is bounded: when it is full, the threads wait.
  `run` never waits.
- `fd` is readable while the queue has a packet. Take packets for some milliseconds in each frame, not without end.
- `Delete`, `Rename`, `TakeFile`, and `Request.save_as` work only below the data folder of the account, and they
  follow no link. The `cache_dir` of an account is inside that folder. A path that breaks the rule gives the failed
  answer (`Renamed(false)`, no bytes, `HttpFailed`), and `Delete` has no answer. For `run_app`, the folder is the
  data folder of the app, and `save_as` can also use its cache folder.
- `save_as` gets only an answer with a status from 200 to 299. The body of another status is in the event.
- `TdOpen` works again after the adapter got `authorizationStateClosed`. With no TDLib on the system, the answer
  is `Td` with `{"@type":"error","code":500,"message":"TDLib is not installed"}`.
- `HelperStart` after `HelperKill` or `HelperClose` waits for the end of the old one, so two helpers of an account
  never run together. `HelperExited` has 128 plus the signal for a helper that was killed.
- The loopback listener ends with the first request that has `code=` or `error=` in its query. Others get a 404.
- `public_only` checks each address that a connection opens, so also after a redirect and a second lookup.
- The keychain service is `thinwire-blood`, with the attributes `service` and `username`. For an app key or a bot
  token that is not there, the entry of the Rust app (`thinwire`) answers. That entry is never changed.
  The list is `shared` in [c/keys.c](c/keys.c). A session is never in it. `THINWIRE_KEYRING=memory` keeps secrets in memory only.
  `telegram.api_id` and `telegram.api_hash` have no account in their name. When the keychain has none, the
  value of the build answers: `scripts/credentials.sh`.
- No log line has a secret, a text, a name, an id, or an address. `HttpFailed.error` has a fixed text.

## Environment

| Name | For |
| --- | --- |
| `THINWIRE_TDJSON` | Path of `libtdjson.so`. Not set: the folder of the program, `/usr/lib/thinwire`, the system |
| `THINWIRE_HELPER_DIR` | Folder of the helper programs. Not set: the folder of the program, `/usr/lib/thinwire` |
| `THINWIRE_KEYRING` | `memory`: no keychain |
| `THINWIRE_AUDIO_SINK` | A GStreamer element in place of the sound device. `fakesink` plays nothing |

It also runs `xdg-open` for pages and files, and `wl-paste` or `xclip` for the clipboard.

A helper gets its own `XDG_DATA_HOME`, `XDG_CONFIG_HOME`, and `XDG_CACHE_HOME` below the data folder of the
account, so it never opens the data of the Rust app.

## Check it

    scripts/blood test host
    scripts/host-checks.sh              # sanitizers, a stand-in desktop and a keyring on a private D-Bus, sound, TDLib
    scripts/blood build host/demo       # a small program that uses it

`host-checks.sh td` needs `THINWIRE_TDJSON`. Tests that open a host set `memory_keys` and folders of their own.
The C code has its rules at the top of [c/th.h](c/th.h).
