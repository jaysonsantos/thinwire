//! The command line of the control endpoint (ADR 0016): `thinwire status`,
//! `thinwire chats`, `thinwire messages`, `thinwire screenshot`,
//! `thinwire ui` (ADR 0017), and `thinwire mcp`.
//!
//! These commands open no window and link no protocol. They ask the
//! thinwire that runs, through [`thinwire_core::control`]. The endpoint is
//! off until the user turns it on in Settings.

use std::ffi::OsString;
use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;

use base64::Engine as _;
use thinwire_core::control::{self, Command, Reply, Target};
use thinwire_core::instance::InstanceLock;

/// The text of `thinwire help`.
pub const USAGE: &str = "\
thinwire                      Start the app.
thinwire status               List the accounts and the unread count.
thinwire chats                List the chats, newest first.
    --account <key>           Only this account, for example telegram or whatsapp#1.
    --limit <n>               The most chats (default 50, 500 at most).
thinwire messages             Show the loaded messages of one chat.
    --account <key>           The account of the chat.
    --chat <id>               The chat id, from `thinwire chats --json`.
    --limit <n>               The most messages, from the newest.
thinwire screenshot [<file>]  Save a PNG of the window (default thinwire.png).
thinwire send <text>          Send a text message to one chat.
    --account <key>           The account of the chat.
    --chat <id>               The chat id, from `thinwire chats --json`.
    Put -- before a text that starts with a dash.
thinwire ui tree              List the widgets of the window: id, role, name.
thinwire ui click <name>      Click the widget with this name.
    --button <b>              primary (default), secondary, or double.
thinwire ui type <text>       Type text into the focused widget.
    --into <name>             Give this widget the focus first.
thinwire ui key <key>         Press a key, for example Enter or Escape.
    --ctrl --shift --alt --command   Hold these modifiers.
thinwire ui scroll [<name>]   Scroll over the widget, or the middle of the window.
    --dx <n> --dy <n>         Points. A positive dy shows older messages.
    Every ui command takes --id <n> in place of a name, and --index <n>
    picks one of the widgets with the same name (0 is the first).
thinwire mcp                  Run an MCP server on stdin and stdout.

Options of every command:
    --json                    Print the reply as one JSON line.
    --instance <path>         The instance.lock of the app to ask.

The app must run, and Settings > Local control must be on.
The ui commands also need \"Let the CLI and MCP use the window\" on.
They act as you: a click or Enter can open a chat or send a message.
The send command needs \"Let the CLI and MCP send messages\" on.
The other commands read. They cannot send a message.
";

/// What one command line asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Print [`USAGE`].
    Help,
    /// Send one request and print its reply.
    Ask {
        command: Command,
        /// Where a picture goes.
        file: Option<PathBuf>,
    },
    /// Run the MCP server.
    Mcp,
}

/// One parsed command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invocation {
    pub action: Action,
    pub json: bool,
    /// The lock path of the app. `None`: the default path.
    pub instance: Option<PathBuf>,
}

/// Parse the arguments after the program name. `Ok(None)`: no control
/// command, so the app starts.
///
/// # Errors
///
/// The text to print, for a command with a wrong argument.
pub fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Option<Invocation>, String> {
    let mut args = args.into_iter();
    let Some(name) = args.next() else {
        return Ok(None);
    };
    let name = name.to_string_lossy().into_owned();
    if !matches!(
        name.as_str(),
        "status"
            | "chats"
            | "messages"
            | "screenshot"
            | "send"
            | "ui"
            | "mcp"
            | "help"
            | "--help"
            | "-h"
    ) {
        // An option is for the app: `--apply-update` of the updater, or an
        // argument that the OS adds. A word that is no command is a typing
        // error, and it must not start the app.
        if name.starts_with('-') {
            return Ok(None);
        }
        return Err(format!("Unknown command: {name}\n\n{USAGE}"));
    }
    if name == "ui" {
        return parse_ui(args).map(Some);
    }
    let mut json = false;
    let mut instance = None;
    let mut account = None;
    let mut chat = None;
    let mut limit = None;
    let mut file = None;
    let mut body = None;
    let mut options = true;
    while let Some(arg) = args.next() {
        let text = arg.to_string_lossy().into_owned();
        if name == "send" && body.is_none() {
            if options && text == "--" {
                options = false;
                continue;
            }
            if !options || !text.starts_with('-') {
                // A message must go out as it was written.
                body = Some(
                    arg.into_string()
                        .map_err(|_| format!("The text is not valid UTF-8.\n\n{USAGE}"))?,
                );
                continue;
            }
        }
        let mut value = |flag: &str| {
            args.next()
                .ok_or_else(|| format!("{flag} needs a value.\n\n{USAGE}"))
        };
        match text.as_str() {
            "--json" => json = true,
            "--instance" => instance = Some(PathBuf::from(value("--instance")?)),
            "--account" if matches!(name.as_str(), "chats" | "messages" | "send") => {
                account = Some(value("--account")?.to_string_lossy().into_owned());
            }
            "--chat" if matches!(name.as_str(), "messages" | "send") => {
                chat = Some(value("--chat")?.to_string_lossy().into_owned());
            }
            "--limit" if matches!(name.as_str(), "chats" | "messages") => {
                let text = value("--limit")?.to_string_lossy().into_owned();
                limit = Some(
                    text.parse::<u32>()
                        .map_err(|_| format!("--limit needs a number.\n\n{USAGE}"))?,
                );
            }
            _ if name == "screenshot" && file.is_none() && !text.starts_with("--") => {
                file = Some(PathBuf::from(arg));
            }
            _ => return Err(format!("Unknown argument: {text}\n\n{USAGE}")),
        }
    }
    let action = match name.as_str() {
        "status" => ask(Command::Status),
        "chats" => ask(Command::Chats { account, limit }),
        "messages" => {
            let (Some(account), Some(chat)) = (account, chat) else {
                return Err(format!("messages needs --account and --chat.\n\n{USAGE}"));
            };
            ask(Command::Messages {
                account,
                chat,
                limit,
            })
        }
        "send" => {
            let (Some(account), Some(chat), Some(text)) = (account, chat, body) else {
                return Err(format!(
                    "send needs --account, --chat, and the text.\n\n{USAGE}"
                ));
            };
            ask(Command::Send {
                account,
                chat,
                text,
            })
        }
        "screenshot" => Action::Ask {
            command: Command::Screenshot,
            file: Some(file.unwrap_or_else(|| PathBuf::from("thinwire.png"))),
        },
        "mcp" => Action::Mcp,
        _ => Action::Help,
    };
    Ok(Some(Invocation {
        action,
        json,
        instance,
    }))
}

/// Parse `thinwire ui <command> ...` (ADR 0017).
fn parse_ui(mut args: impl Iterator<Item = OsString>) -> Result<Invocation, String> {
    let usage = |text: &str| format!("{text}\n\n{USAGE}");
    let sub = args
        .next()
        .map(|arg| arg.to_string_lossy().into_owned())
        .ok_or_else(|| usage("ui needs a command: tree, click, type, key, or scroll."))?;
    if !matches!(sub.as_str(), "tree" | "click" | "type" | "key" | "scroll") {
        return Err(usage(&format!("Unknown ui command: {sub}")));
    }
    let mut json = false;
    let mut instance = None;
    let mut target = Target::default();
    let mut word = None;
    let mut button = None;
    let mut into = None;
    let mut modifiers = Vec::new();
    let (mut dx, mut dy) = (0, 0);
    while let Some(arg) = args.next() {
        let text = arg.to_string_lossy().into_owned();
        let mut value = |flag: &str| {
            args.next()
                .map(|value| value.to_string_lossy().into_owned())
                .ok_or_else(|| usage(&format!("{flag} needs a value.")))
        };
        let number = |flag: &str, text: String| {
            text.parse::<i64>()
                .map_err(|_| usage(&format!("{flag} needs a number.")))
        };
        match text.as_str() {
            "--json" => json = true,
            "--instance" => instance = Some(PathBuf::from(value("--instance")?)),
            "--id" if sub != "tree" && sub != "key" => {
                let id = number("--id", value("--id")?)?;
                target.id = Some(u64::try_from(id).map_err(|_| usage("--id is 0 or more."))?);
            }
            "--index" if sub != "tree" && sub != "key" => {
                let index = number("--index", value("--index")?)?;
                target.index =
                    Some(u32::try_from(index).map_err(|_| usage("--index is 0 or more."))?);
            }
            "--button" if sub == "click" => button = Some(value("--button")?),
            "--into" if sub == "type" => into = Some(value("--into")?),
            "--ctrl" | "--shift" | "--alt" | "--command" if sub == "key" => {
                modifiers.push(text.trim_start_matches("--").to_owned());
            }
            "--dx" if sub == "scroll" => {
                dx = i32::try_from(number("--dx", value("--dx")?)?)
                    .map_err(|_| usage("--dx is too large."))?;
            }
            "--dy" if sub == "scroll" => {
                dy = i32::try_from(number("--dy", value("--dy")?)?)
                    .map_err(|_| usage("--dy is too large."))?;
            }
            _ if sub != "tree" && word.is_none() && !text.starts_with("--") => word = Some(text),
            _ => return Err(usage(&format!("Unknown argument: {text}"))),
        }
    }
    let command = match sub.as_str() {
        "tree" => Command::UiTree,
        "click" => {
            target.name = word;
            if target.is_none() {
                return Err(usage("ui click needs a name or --id."));
            }
            Command::UiClick { target, button }
        }
        "type" => {
            let Some(text) = word else {
                return Err(usage("ui type needs the text."));
            };
            target.name = into;
            Command::UiType { text, target }
        }
        "key" => {
            let Some(key) = word else {
                return Err(usage("ui key needs a key name."));
            };
            Command::UiKey { key, modifiers }
        }
        _ => {
            target.name = word;
            Command::UiScroll { target, dx, dy }
        }
    };
    Ok(Invocation {
        action: ask(command),
        json,
        instance,
    })
}

const fn ask(command: Command) -> Action {
    Action::Ask {
        command,
        file: None,
    }
}

/// Run one command line. The result is the exit code of the process.
#[must_use]
pub fn run(invocation: Invocation) -> ExitCode {
    let lock = invocation.instance.or_else(InstanceLock::default_path);
    match invocation.action {
        Action::Help => {
            print!("{USAGE}");
            ExitCode::SUCCESS
        }
        Action::Mcp => {
            let Some(lock) = lock else {
                eprintln!("thinwire has no data folder on this system.");
                return ExitCode::FAILURE;
            };
            let stdin = std::io::stdin().lock();
            let stdout = std::io::stdout().lock();
            crate::mcp::serve(stdin, stdout, |command| control::ask(&lock, command));
            ExitCode::SUCCESS
        }
        Action::Ask { command, file } => {
            let Some(lock) = lock else {
                eprintln!("thinwire has no data folder on this system.");
                return ExitCode::FAILURE;
            };
            let reply = match control::ask(&lock, &command) {
                Ok(reply) => reply,
                Err(error) => {
                    eprintln!("{error}");
                    return ExitCode::FAILURE;
                }
            };
            let failed = matches!(reply, Reply::Error { .. });
            let shown = if invocation.json {
                serde_json::to_string(&reply).map_err(|error| error.to_string())
            } else {
                text(&reply, file.as_deref())
            };
            match shown {
                // The text of an error is for a person. A JSON line is for
                // a program, which reads stdout.
                Ok(text) if failed && !invocation.json => eprintln!("{text}"),
                Ok(text) => {
                    // A closed pipe (`thinwire chats | head`) is not an error.
                    let _ = writeln!(std::io::stdout(), "{text}");
                }
                Err(error) => {
                    eprintln!("{error}");
                    return ExitCode::FAILURE;
                }
            }
            if failed {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            }
        }
    }
}

/// The reply as text for a person. A picture goes to `file`.
///
/// # Errors
///
/// The picture could not be written.
pub fn text(reply: &Reply, file: Option<&std::path::Path>) -> Result<String, String> {
    Ok(match reply {
        Reply::Status {
            accounts, unread, ..
        } => {
            let mut out = format!("Unread chats: {unread}");
            for row in accounts {
                out.push_str(&format!(
                    "\n{}\t{}\t{}\tunread chats {}",
                    row.account, row.name, row.state, row.unread
                ));
            }
            out
        }
        Reply::Chats { chats } => {
            let rows: Vec<String> = chats
                .iter()
                .map(|row| {
                    format!(
                        "{}\t{}\t{}\t{}\t{}",
                        row.account,
                        row.id,
                        row.unread,
                        one_line(&row.title),
                        one_line(&row.preview)
                    )
                })
                .collect();
            if rows.is_empty() {
                "No chats.".to_owned()
            } else {
                rows.join("\n")
            }
        }
        Reply::Messages { loaded: false, .. } => {
            "This chat is not loaded. Open it in the thinwire window first.".to_owned()
        }
        Reply::Messages { messages, .. } => messages
            .iter()
            .map(|row| {
                let who = if row.outbound { "You" } else { &row.sender };
                let media = row
                    .media
                    .as_deref()
                    .map_or_else(String::new, |kind| format!(" [{kind}]"));
                format!(
                    "{}\t{}\t{}{media}",
                    time(row.sent_at),
                    one_line(who),
                    one_line(&row.text)
                )
            })
            .collect::<Vec<_>>()
            .join("\n"),
        Reply::Screenshot {
            width,
            height,
            png_base64,
            ..
        } => {
            let file = file.unwrap_or_else(|| std::path::Path::new("thinwire.png"));
            let png = base64::engine::general_purpose::STANDARD
                .decode(png_base64)
                .map_err(|_| "The picture in the reply is not valid.".to_owned())?;
            std::fs::write(file, png)
                .map_err(|error| format!("{} was not written: {error}", file.display()))?;
            format!("{} ({width} x {height})", file.display())
        }
        Reply::UiTree { widgets } => widgets
            .iter()
            .map(|row| {
                let value = row
                    .value
                    .as_deref()
                    .map_or_else(String::new, |value| format!(" = {}", one_line(value)));
                format!(
                    "{}\t{}\t{}{value}\t{:.0},{:.0} {:.0}x{:.0}{}{}\t{}",
                    row.id,
                    row.role,
                    one_line(&row.name),
                    row.x,
                    row.y,
                    row.width,
                    row.height,
                    if row.focused { " focused" } else { "" },
                    if row.disabled { " disabled" } else { "" },
                    row.actions.join(","),
                )
            })
            .collect::<Vec<_>>()
            .join("\n"),
        Reply::Done => "Done.".to_owned(),
        Reply::Error { message, .. } => message.clone(),
    })
}

/// Text on one line: a row of the output is one chat or one message.
fn one_line(text: &str) -> String {
    text.replace(['\n', '\r', '\t'], " ")
}

/// Local date and time of a Unix time in seconds.
fn time(seconds: i64) -> String {
    chrono::DateTime::from_timestamp(seconds, 0).map_or_else(
        || seconds.to_string(),
        |utc| {
            utc.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use thinwire_core::control::{ChatInfo, ErrorCode, MessageInfo};

    fn parsed(args: &[&str]) -> Result<Option<Invocation>, String> {
        parse(args.iter().map(OsString::from))
    }

    #[test]
    fn ui_commands_parse_their_target_and_options() {
        let click = parsed(&["ui", "click", "Send", "--button", "double", "--index", "2"])
            .expect("ok")
            .expect("command");
        assert_eq!(
            click.action,
            ask(Command::UiClick {
                target: Target {
                    id: None,
                    name: Some("Send".into()),
                    index: Some(2),
                },
                button: Some("double".into()),
            })
        );
        let typed = parsed(&["ui", "type", "hello", "--into", "Message", "--json"])
            .expect("ok")
            .expect("command");
        assert!(typed.json);
        assert_eq!(
            typed.action,
            ask(Command::UiType {
                text: "hello".into(),
                target: Target {
                    name: Some("Message".into()),
                    ..Target::default()
                },
            })
        );
        assert_eq!(
            parsed(&["ui", "key", "Enter", "--ctrl"])
                .expect("ok")
                .expect("command")
                .action,
            ask(Command::UiKey {
                key: "Enter".into(),
                modifiers: vec!["ctrl".into()],
            })
        );
        assert_eq!(
            parsed(&["ui", "scroll", "--dy", "-200"])
                .expect("ok")
                .expect("command")
                .action,
            ask(Command::UiScroll {
                target: Target::default(),
                dx: 0,
                dy: -200,
            })
        );
        assert_eq!(
            parsed(&["ui", "tree"])
                .expect("ok")
                .expect("command")
                .action,
            ask(Command::UiTree)
        );
        for wrong in [
            &["ui"][..],
            &["ui", "drag"],
            &["ui", "click"],
            &["ui", "type"],
            &["ui", "tree", "extra"],
            &["ui", "key", "Enter", "--into", "x"],
        ] {
            assert!(parsed(wrong).is_err(), "{wrong:?}");
        }
    }

    #[test]
    fn no_argument_and_an_unknown_first_argument_start_the_app() {
        assert_eq!(parsed(&[]), Ok(None));
        assert_eq!(parsed(&["--apply-update", "/a", "/b"]), Ok(None));
        assert_eq!(parsed(&["-psn_0_1"]), Ok(None));
    }

    #[test]
    fn each_command_parses_its_arguments() {
        let status = parsed(&["status", "--json"]).expect("ok").expect("command");
        assert!(status.json);
        assert_eq!(status.action, ask(Command::Status));

        let chats = parsed(&["chats", "--account", "telegram#1", "--limit", "5"])
            .expect("ok")
            .expect("command");
        assert_eq!(
            chats.action,
            ask(Command::Chats {
                account: Some("telegram#1".into()),
                limit: Some(5),
            })
        );

        let messages = parsed(&[
            "messages",
            "--chat",
            "42",
            "--account",
            "signal",
            "--instance",
            "/tmp/x/instance.lock",
        ])
        .expect("ok")
        .expect("command");
        assert_eq!(
            messages.instance,
            Some(PathBuf::from("/tmp/x/instance.lock"))
        );
        assert_eq!(
            messages.action,
            ask(Command::Messages {
                account: "signal".into(),
                chat: "42".into(),
                limit: None,
            })
        );

        let shot = parsed(&["screenshot", "out.png"])
            .expect("ok")
            .expect("command");
        assert_eq!(
            shot.action,
            Action::Ask {
                command: Command::Screenshot,
                file: Some(PathBuf::from("out.png")),
            }
        );
        let shot = parsed(&["screenshot"]).expect("ok").expect("command");
        assert_eq!(
            shot.action,
            Action::Ask {
                command: Command::Screenshot,
                file: Some(PathBuf::from("thinwire.png")),
            }
        );
        assert_eq!(
            parsed(&["mcp"]).expect("ok").expect("command").action,
            Action::Mcp
        );
        assert_eq!(
            parsed(&["--help"]).expect("ok").expect("command").action,
            Action::Help
        );
    }

    #[test]
    fn a_wrong_argument_is_an_error_with_the_usage() {
        for args in [
            &["messages", "--account", "telegram"][..],
            &["chats", "--limit", "many"],
            &["chats", "--limit"],
            &["status", "--chat", "1"],
            &["status", "send"],
            &["screenshot", "a.png", "b.png"],
        ] {
            let error = parsed(args).expect_err("an error");
            assert!(error.contains("thinwire status"), "{error}");
        }
    }

    #[test]
    fn an_unknown_word_does_not_start_the_app() {
        for name in ["type", "click", "reply", "chat"] {
            let error = parsed(&[name, "x"]).expect_err("not a command");
            assert!(error.starts_with("Unknown command"), "{error}");
        }
        assert!(USAGE.contains("They cannot send a message."));
    }

    #[test]
    fn send_takes_the_account_the_chat_and_the_text() {
        let send = |args: &[&str]| parsed(args).expect("ok").expect("command").action;
        let expected = |text: &str| {
            ask(Command::Send {
                account: "telegram".into(),
                chat: "-42".into(),
                text: text.into(),
            })
        };
        assert_eq!(
            send(&["send", "see you", "--account", "telegram", "--chat", "-42"]),
            expected("see you")
        );
        // A text that looks like an option goes after "--".
        assert_eq!(
            send(&[
                "send",
                "--account",
                "telegram",
                "--chat",
                "-42",
                "--",
                "--json"
            ]),
            expected("--json")
        );
        for args in [
            &["send", "--account", "telegram", "--chat", "-42"][..],
            &["send", "hi", "--account", "telegram"][..],
            &[
                "send",
                "two",
                "words",
                "--account",
                "telegram",
                "--chat",
                "-42",
            ][..],
        ] {
            assert!(parsed(args).is_err(), "{args:?}");
        }
    }

    #[test]
    fn a_reply_prints_one_row_for_each_chat_and_message() {
        let chats = Reply::Chats {
            chats: vec![ChatInfo {
                account: "telegram".into(),
                id: "42".into(),
                title: "Book\tclub".into(),
                preview: "line one\nline two".into(),
                unread: 3,
                muted: false,
                group: true,
                last_at: 0,
            }],
        };
        assert_eq!(
            text(&chats, None).expect("text"),
            "telegram\t42\t3\tBook club\tline one line two"
        );
        let messages = Reply::Messages {
            loaded: true,
            messages: vec![MessageInfo {
                id: "1".into(),
                sender_id: None,
                sender: "Ada".into(),
                text: "hello".into(),
                outbound: true,
                sent_at: 0,
                edited: false,
                delivery: Some("sent".into()),
                reply_to: None,
                media: Some("photo".into()),
            }],
        };
        let line = text(&messages, None).expect("text");
        assert!(line.ends_with("\tYou\thello [photo]"), "{line}");
        let not_loaded = Reply::Messages {
            loaded: false,
            messages: Vec::new(),
        };
        assert!(
            text(&not_loaded, None)
                .expect("text")
                .contains("not loaded")
        );
        let off = Reply::error(ErrorCode::Off, "Local control is off.");
        assert_eq!(text(&off, None).expect("text"), "Local control is off.");
    }

    #[test]
    fn a_picture_goes_to_the_file() {
        let folder = std::env::temp_dir().join(format!("tw-cli-{}", std::process::id()));
        std::fs::create_dir_all(&folder).expect("folder");
        let file = folder.join("shot.png");
        let reply = Reply::Screenshot {
            width: 1,
            height: 1,
            pixels_per_point: 1.0,
            png_base64: base64::engine::general_purpose::STANDARD.encode(b"png bytes"),
        };
        let line = text(&reply, Some(&file)).expect("text");
        assert!(line.ends_with("(1 x 1)"), "{line}");
        assert_eq!(std::fs::read(&file).expect("file"), b"png bytes");
        let _ = std::fs::remove_dir_all(folder);
    }
}
