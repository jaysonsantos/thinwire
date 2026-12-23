# thinwire in Blood — agent notes

A second implementation of thinwire, written in [Blood](https://github.com/anomalyco/blood) 0.0.19, for Linux.
The Rust program in `../crates` is the contract: same features, same words on the screen, same rules.
The product rules of `../CLAUDE.md` apply here too (gates, risk texts, no secrets in logs, no AGPL code in the app).

## Commands

Run them from any folder. `scripts/blood` sets the environment.

    blood/scripts/setup.sh                 # one time: pkg/ and .deps/
    blood/scripts/blood check NAME --all-errors
    blood/scripts/blood test NAME          # add -k WORD to select
    blood/scripts/blood lint NAME
    blood/scripts/build.sh                 # the program, in blood/build/ (`--dev`: fast, no optimization)
    blood/scripts/check.sh                 # everything: check, lint, tests, and three random walks
    blood/build/thinwire --walk SEED STEPS all show

`NAME` is a package folder: `model`, `telegram`, `desk`, and so on. `check` and `test` load every package of the
workspace, so one broken file stops them all. `build` needs `lld`.

A test run of the program uses folders of its own (`XDG_DATA_HOME`, `XDG_CONFIG_HOME`, `XDG_CACHE_HOME`) and
`THINWIRE_KEYRING=memory`. Never point one at the data of the user, and give each command `--instance`.

## Layout

| Folder | Namespace | What |
| --- | --- | --- |
| `model/` | `tw` | Types and pure rules that every part shares: accounts, messages, `Command`, `Event`, `Effect`, `HostEvent` |
| `core/` | `core` | State of the app as a pure state machine: intents in, commands out. No I/O, no window |
| `telegram/` | `telegram` | Adapter: TDLib JSON lines |
| `discord/`, `slack/` | `discord`, `slack` | Adapters: HTTP and web socket |
| `helper/` | `helper` | Adapter for WhatsApp and Signal: the JSON lines of `thinwire-ipc` to the AGPL helper programs of `../crates` |
| `host/` | `host` | The C code for the outside world: TDLib, HTTP, child processes, keychain, D-Bus, media players |
| `prefs/`, `qr/`, `cards/`, `update/`, `control/` | the same names | Settings file, QR codes, link cards, nightly check, control endpoint with CLI and MCP |
| `emoji/` | `emoji` | Color emoji of the system, drawn with Pango (C code) |
| `desk/` | `desk` | Window, drawing, and `main`. `walk` and `shot` run it with no screen |
| `patches/` | | Changes to `pkg/ui`, which `setup.sh` applies |
| `pkg/`, `.deps/`, `build/` | | Not in git |

## Shape of the program

One thread runs everything that is Blood. The C code in `host/` owns the other threads and puts what happens
into one queue with an `eventfd`. The window loop watches that descriptor.

    host event -> adapter -> tw.Event -> core -> tw.Command -> adapter -> tw.Effect -> host

An adapter is a pure state machine with this surface, and it never blocks, sleeps, or reads a clock:

    pub struct Adapter { .. }
    pub fn Adapter.new(account: tw.Account) -> Adapter
    pub fn capabilities() -> tw.Capabilities
    pub fn Adapter.ask(mut a: Adapter, move command: tw.Command, now_ms: i64, mut out: tw.Out)
    pub fn Adapter.wake(mut a: Adapter, move event: tw.HostEvent, now_ms: i64, mut out: tw.Out)

`ask` takes a command of the core. `wake` takes something that happened outside. Both put events and effects
into `out`. So a test gives lines in and looks at lines out, with no network.

- The host sends `HostEvent.Start` first, with the data folder of the account.
- Secrets have the names of the Rust program (`telegram.api_id`, `discord.bot_token`, …), and the host adds the
  account (`#n`). `SecretGet` answers with `HostEvent.Secret`.
- The app data is in `thinwire-blood`, not in `thinwire`: this program never opens a session of the Rust program.
  It reads the app keys and the bot tokens of the Rust program from the keychain, and never writes them.
- Never write message text, names, ids, phone numbers, codes, or tokens to a log or an error text.

## The window

`desk` draws every part itself. Blood's GUI gives the window, the text, the pictures, and the input.

- The layout runs in the update (`App.lay_out`) and writes a `Scene`: groups of fills, texts, and pictures, and
  zones. One root node takes all input. Zones serve clicks, hover, the keyboard focus, and the control endpoint.
- An event acts on the last layout. More than one event can come between two frames, so `App.fresh` lays out
  first. Do not use a paragraph or a zone of a layout after the text or the core changed.
- A field that the window does not show has no focus.
- Side effects go into `Ui.errands`. `Wires` does them and connects the adapters and the host.
- Every new part must keep its size at 0 or more in a small window. The random walk checks this.

## Blood in this repository

- Every public item has a `///` doc line. Text is short, plain English. No comment that repeats the code.
- `blood check` is the fast loop. It names the fix in most errors.
- Every rule with a list of cases gets a property test: `test "x" (seed: u64, mut t: std.Tape)`, with `t.pick(n)`
  (0 to n-1), `t.bool()`, `t.utf8(max)`. A protocol with an order of steps (restart, send, paging, login) gets a
  model with `pkg/verify`: `Model<S, A>` with `init`, `actions`, `step`, and `check`.
- Things that surprise:
    - Functions on text are in `std.text`, also callable as methods: `s.find("x") ?? s.len()`, `s.trim()`,
      `s.ascii_lower_str()`, `std.text.join(parts, ", ")`, `s.byte(i)`, `s[a..b]` (a view), `s.push("x")`.
      There is no `+` and no `as_bytes`.
    - `.to_owned()` is only for a `view`. For a `str`, use `.clone()`. A view does not leave its function: `.clone()` it.
    - A `char` value has the type `std.text.Char`. Its tests are functions: `std.text.is_whitespace(c)`.
    - A trailing closure in an `if` or `while` header needs parentheses: `if xs.any({ x => x > 1 }) { }`.
    - A `$` in text is `$$`.
    - Arithmetic is checked. `u64` minus a larger value traps: compare first. A trap ends the program, so data
      from outside must never reach an index, a slice, or a conversion with no check.
    - `match` on a value that is not `Copy` borrows it. `match move x` takes it apart.
    - `Map` has no seed. For keys that another person chooses, use `std.SecureMap` or an `std.OrderedMap` with a
      size limit.
    - JSON: `std.json.Doc.parse(text)`, then `doc.root().get("k")`, `as_str`, `as_i64`, `elems`, `fields`.
      Output: `std.json.ObjectBuilder`. TDLib and Discord send ids of 64 bits, also as text: read both.
    - A closure does not outlive its call, and a function name is not a closure: `{ x => f(x) }`.
    - `let .Ok(v) = try f() else { return }` takes an error apart, and `let _ = try f()` drops it. A `catch` that
      names its failures (`std.sys.IoError { .. } =>`) passes the lint, a catch-all does not.
    - `s[a..b]` traps inside a letter: use `is_char_boundary`. `std.text.char_start_before(at)` also wants a
      boundary. `std.text.trim` knows ASCII only. A text with `"${x}"` of an enum has the type name in it.
    - A value in a struct literal moves. `p.f(p.field)` with a `mut p` does not compile: bind the field first.
    - A `catch` arm with more than one line needs braces.
    - `const` text is not a `match` pattern. There are no range patterns.
    - Property tests run in a VM with 64 MiB. They refuse host effects (`dbg`, `std.enc.push_percent`) and
      `pkg/image`. For those, loop over `std.tape.fresh(seed)` in a plain test.
    - A program that provides `std.os.Libc` or an extern service needs `ffi: Ffi {}` in its package.
    - Open `std.sys.Signals` before a thread starts, or the thread takes the signal.
    - `ui`: the space bar comes as a key, not as text. Ctrl is `mods.cmd` on Linux. A window has 256 pictures at most.
- The sources of the standard library are not in the compiler folder. `blood map --sig 'std.json.*'`,
  `blood show --docs NAME`, and `blood guide TOPIC` answer most questions.
