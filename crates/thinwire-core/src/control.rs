//! The control endpoint: other programs of this user ask the running
//! thinwire for its chats, its messages, and a picture of its window
//! (ADR 0016). With a second switch, they also use the window: they read
//! its widgets, click, type, press keys, and scroll (ADR 0017).
//!
//! Only one process can own the sessions ([`crate::instance`]). So the
//! command line and the MCP server do not link the protocols: they ask the
//! process that holds the instance lock.
//!
//! The endpoint is next to [`instance.lock`](crate::instance::LOCK_FILE_NAME):
//! a Unix socket with mode `0600`, or on Windows a named pipe that only its
//! owner can open. It has the transport of the show endpoint
//! ([`crate::show`]) and its own name.
//!
//! One connection carries one request line and one reply line, as JSON. A
//! request has the [`CONTROL_VERSION`] of its sender. A request of another
//! version gets [`ErrorCode::Version`], because the installed app and a
//! newer command line can talk to each other.
//!
//! A read request does not change the state of the core: its answer
//! comes from a [`View`], which cannot change it. So a read request opens
//! no chat, marks nothing as read, and sends no message. The endpoint is
//! off until the user turns it on (`local_control` in `settings.toml`),
//! and no request can turn it on.
//!
//! A window request ([`Command::is_window`]) acts as the user at the
//! window: a click can open a chat, and Enter can send a message. The
//! frontend answers it. It needs a second switch (`local_control_ui`),
//! also off until the user turns it on. Its answer for a frontend with
//! no window is [`ErrorCode::Unsupported`].
//!
//! [`Command::Send`] sends a text message to one chat (ADR 0018). It opens
//! no chat and marks nothing as read. It needs a switch of its own
//! (`local_control_send`), also off until the user turns it on. The
//! frontend gives it to [`crate::Core::control_send`].
//!
//! The lines carry message text. `Debug` of a request or a reply shows no
//! user data, and no log line has a body.

use std::io::{self, ErrorKind, Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use thinwire_protocol::{AccountState, ChatMessage, Conversation, Delivery, ProtocolId};

use crate::View;
use crate::show::{Endpoint, pause_until, transport, write_all_bounded};

/// Socket file name, next to `instance.lock`.
pub const CONTROL_FILE_NAME: &str = "instance.control";

/// The version of the request and reply lines. Raise it for a change that
/// an older peer cannot read. A new optional field needs no new version.
/// A new command needs none too: an older app answers it with
/// [`ErrorCode::BadRequest`], and an older client never sends it.
pub const CONTROL_VERSION: u32 = 1;

/// The longest request line, in bytes.
const REQUEST_LIMIT: usize = 64 * 1024;
/// The longest reply line, in bytes. A picture of a large window on a
/// high-density display is some megabytes as a PNG in base64.
const REPLY_LIMIT: usize = 64 * 1024 * 1024;
/// How long a client may take to send its request.
const REQUEST_TIME: Duration = Duration::from_secs(2);
/// How long the frontend may take to answer. A picture waits for a frame.
const ANSWER_TIME: Duration = Duration::from_secs(10);
/// How long the write of one reply may take.
const WRITE_TIME: Duration = Duration::from_secs(10);
/// Connections served at the same time. One more is closed at once.
const MAX_CONNECTIONS: usize = 8;

/// The most chats or messages of one reply, and the count with no `limit`.
pub const MAX_ROWS: u32 = 500;
/// The count of chats or messages of a reply with no `limit`.
pub const DEFAULT_ROWS: u32 = 50;

/// What a client asks for.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case")]
pub enum Command {
    /// The accounts and the unread count.
    Status,
    /// The chats of every account, newest first.
    Chats {
        /// Only the chats of this account ([`ProtocolId::key`]).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        account: Option<String>,
        /// The most chats. [`DEFAULT_ROWS`] when absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<u32>,
    },
    /// The loaded messages of one chat, the newest last.
    Messages {
        /// The account of the chat ([`ProtocolId::key`]).
        account: String,
        /// The chat id, as [`ChatInfo::id`] has it.
        chat: String,
        /// The most messages, counted from the newest. [`DEFAULT_ROWS`]
        /// when absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<u32>,
    },
    /// A picture of the window, as it is now.
    Screenshot,
    /// Send a text message to one chat (ADR 0018). It needs a switch of its
    /// own.
    Send {
        account: String,
        chat: String,
        text: String,
    },
    /// The widgets of the window, from its accessibility tree.
    UiTree,
    /// Click a widget.
    UiClick {
        #[serde(flatten)]
        target: Target,
        /// "primary" (the default), "secondary" (the context menu), or
        /// "double".
        #[serde(default, skip_serializing_if = "Option::is_none")]
        button: Option<String>,
    },
    /// Type text. With a target, the widget gets the focus first.
    UiType {
        text: String,
        #[serde(flatten)]
        target: Target,
    },
    /// Press and release one key, for example "Enter" or "Escape", with
    /// modifiers ("ctrl", "shift", "alt", "command").
    UiKey {
        key: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        modifiers: Vec<String>,
    },
    /// Scroll with the mouse wheel over a widget, or over the middle of
    /// the window. A positive `dy` moves the content down: it shows the
    /// older part of a thread.
    UiScroll {
        #[serde(flatten)]
        target: Target,
        /// Points.
        #[serde(default)]
        dx: i32,
        /// Points.
        #[serde(default)]
        dy: i32,
    },
}

/// The widget of a window request. A widget [`id`](WidgetInfo::id) wins.
/// Else the name finds the widgets with exactly that name, and `index`
/// picks one of them (0, the first, when absent). With neither, the
/// request has no target.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Target {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index: Option<u32>,
}

impl Target {
    /// `true` when the request names no widget.
    #[must_use]
    pub const fn is_none(&self) -> bool {
        self.id.is_none() && self.name.is_none()
    }
}

impl Command {
    /// The name of the command, with no user data.
    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self {
            Self::Status => "status",
            Self::Chats { .. } => "chats",
            Self::Messages { .. } => "messages",
            Self::Screenshot => "screenshot",
            Self::Send { .. } => "send",
            Self::UiTree => "ui_tree",
            Self::UiClick { .. } => "ui_click",
            Self::UiType { .. } => "ui_type",
            Self::UiKey { .. } => "ui_key",
            Self::UiScroll { .. } => "ui_scroll",
        }
    }

    /// `true` for a request that uses the window (ADR 0017). The frontend
    /// answers it, and it needs the second switch.
    #[must_use]
    pub const fn is_window(&self) -> bool {
        matches!(
            self,
            Self::UiTree
                | Self::UiClick { .. }
                | Self::UiType { .. }
                | Self::UiKey { .. }
                | Self::UiScroll { .. }
        )
    }
}

impl std::fmt::Debug for Command {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Command")
            .field("name", &self.name())
            .finish_non_exhaustive()
    }
}

/// One request line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    /// [`CONTROL_VERSION`] of the sender.
    pub version: u32,
    #[serde(flatten)]
    pub command: Command,
}

/// Why a request has no result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// The user did not turn the endpoint on.
    Off,
    /// The line is not a request of this version.
    BadRequest,
    /// The request has another [`CONTROL_VERSION`].
    Version,
    /// No such account or chat.
    NotFound,
    /// The app is closing.
    Closing,
    /// No answer in time. A picture needs a frame of the window.
    Timeout,
    /// This frontend cannot do it.
    Unsupported,
    /// The window switch is off: Settings > Local control.
    WindowOff,
    /// The send switch is off: Settings > Local control.
    SendOff,
    /// The message did not go out.
    NotSent,
}

/// One account of the sidebar.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountInfo {
    /// [`ProtocolId::key`]: "telegram", "telegram#1".
    pub account: String,
    /// [`ProtocolId::label`]: "Telegram", "Telegram 2".
    pub name: String,
    /// "linked", "linking", or "unlinked".
    pub state: String,
    /// The count of the chats of this account that have unread messages
    /// and are not muted. A forum is one chat.
    pub unread: u32,
}

/// One chat of the chat list.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatInfo {
    pub account: String,
    pub id: String,
    pub title: String,
    pub preview: String,
    pub unread: u32,
    pub muted: bool,
    pub group: bool,
    /// The time of the newest message, in seconds of Unix time. 0 with no
    /// message.
    pub last_at: i64,
}

/// One message of a thread.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageInfo {
    pub id: String,
    /// The id of the sender. Two people can have one name, and a name can
    /// change. An own message has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender_id: Option<String>,
    /// The sender name, for a person who reads the reply.
    pub sender: String,
    pub text: String,
    pub outbound: bool,
    /// Seconds of Unix time.
    pub sent_at: i64,
    pub edited: bool,
    /// For an own message: "sending", "sent", "read", or "not sent".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<String>,
    /// The id of the message that this one answers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
    /// "photo", "audio", "video", or "file".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media: Option<String>,
}

/// One widget of the window. The place is in points of the UI, from the
/// top left corner of the window.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct WidgetInfo {
    /// The id for [`Target::id`]. It is valid while the widget shows.
    pub id: u64,
    /// The AccessKit role: "Button", "TextInput", "Label", and so on.
    pub role: String,
    /// The name that a screen reader reads. Empty with no name.
    pub name: String,
    /// The text of a text field, or the value of a control.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub focused: bool,
    pub disabled: bool,
    /// What the widget takes: "click", "focus", "set_value".
    pub actions: Vec<String>,
}

/// One reply line.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "reply", rename_all = "snake_case")]
pub enum Reply {
    Status {
        /// [`CONTROL_VERSION`] of the app.
        version: u32,
        accounts: Vec<AccountInfo>,
        /// The count of the chats of every account that have unread
        /// messages and are not muted. A forum is one chat.
        unread: u32,
    },
    Chats {
        chats: Vec<ChatInfo>,
    },
    Messages {
        /// `false`: the core has no page of this chat yet. The user opens
        /// the chat in the window to load it.
        loaded: bool,
        messages: Vec<MessageInfo>,
    },
    Screenshot {
        /// The size of the picture, in pixels.
        width: u32,
        height: u32,
        /// Pixels for each point of the UI.
        pixels_per_point: f32,
        /// The PNG file, in standard base64.
        png_base64: String,
    },
    /// The widgets of the window that have a name or take an action.
    UiTree {
        widgets: Vec<WidgetInfo>,
    },
    /// [`Command::Send`]: the account took the message.
    /// [`Command::UiClick`] and the other window requests: the window took
    /// the input. The window draws the result in the next
    /// frame: a [`Command::UiTree`] or a picture after this shows it.
    Done,
    Error {
        code: ErrorCode,
        message: String,
    },
}

impl Reply {
    /// An error reply.
    #[must_use]
    pub fn error(code: ErrorCode, message: impl Into<String>) -> Self {
        Self::Error {
            code,
            message: message.into(),
        }
    }

    /// The reply while the window switch is off.
    #[must_use]
    pub fn window_off() -> Self {
        Self::error(
            ErrorCode::WindowOff,
            "Window control is off. Turn it on in thinwire: Settings > Local control > Let the CLI and MCP use the window.",
        )
    }

    /// The reply while the send switch is off.
    #[must_use]
    pub fn send_off() -> Self {
        Self::error(
            ErrorCode::SendOff,
            "Sending is off. Turn it on in thinwire: Settings > Local control > Let the CLI and MCP send messages.",
        )
    }

    /// The reply to a send with no answer from the account. The message can
    /// still go out, so a program must not send it again blindly.
    #[must_use]
    pub fn send_unknown() -> Self {
        Self::error(
            ErrorCode::Timeout,
            "No answer yet. The message can still go out. Read the chat before you send it again.",
        )
    }

    /// The reply while the endpoint is off.
    #[must_use]
    pub fn off() -> Self {
        Self::error(
            ErrorCode::Off,
            "Local control is off. Turn it on in thinwire: Settings > Local control.",
        )
    }
}

impl std::fmt::Debug for Reply {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Status { accounts, .. } => f
                .debug_struct("Status")
                .field("accounts", &accounts.len())
                .finish_non_exhaustive(),
            Self::Chats { chats } => f
                .debug_struct("Chats")
                .field("chats", &chats.len())
                .finish(),
            Self::Messages { loaded, messages } => f
                .debug_struct("Messages")
                .field("loaded", loaded)
                .field("messages", &messages.len())
                .finish(),
            Self::Screenshot { width, height, .. } => f
                .debug_struct("Screenshot")
                .field("width", width)
                .field("height", height)
                .finish_non_exhaustive(),
            Self::UiTree { widgets } => f
                .debug_struct("UiTree")
                .field("widgets", &widgets.len())
                .finish(),
            Self::Done => f.write_str("Done"),
            // The message of an error is fixed text of this module or of
            // the frontend. It has no user data.
            Self::Error { code, .. } => f
                .debug_struct("Error")
                .field("code", code)
                .finish_non_exhaustive(),
        }
    }
}

/// Answer `command` from the state. A [`View`] cannot change the core, so
/// no chat opens, nothing is marked as read, and no command goes to an
/// adapter.
///
/// [`Command::Screenshot`] needs a window: the frontend answers it before
/// it calls this function.
#[must_use]
pub fn answer(view: &View<'_>, command: &Command) -> Reply {
    if !view.local_control() {
        return Reply::off();
    }
    match command {
        Command::Status => status(view),
        Command::Chats { account, limit } => chats(view, account.as_deref(), *limit),
        Command::Messages {
            account,
            chat,
            limit,
        } => messages(view, account, chat, *limit),
        Command::Screenshot => Reply::error(ErrorCode::Unsupported, "This frontend has no window."),
        // A send changes the core: the frontend calls
        // [`crate::Core::control_send`].
        Command::Send { .. } => Reply::error(ErrorCode::Unsupported, "A view cannot send."),
        _ if !view.local_control_ui() => Reply::window_off(),
        Command::UiTree
        | Command::UiClick { .. }
        | Command::UiType { .. }
        | Command::UiKey { .. }
        | Command::UiScroll { .. } => {
            Reply::error(ErrorCode::Unsupported, "This frontend has no window.")
        }
    }
}

fn status(view: &View<'_>) -> Reply {
    let accounts = view
        .accounts
        .iter()
        .filter(|row| row.signal_retained.is_none() && view.account_surface_visible(row.caps.id))
        // A new account after account 0 is no account before it links.
        .filter(|row| row.caps.id.slot() == 0 || !view.is_unfinished(row.caps.id))
        .map(|row| AccountInfo {
            account: row.caps.id.key(),
            name: row.caps.id.label(),
            state: match row.state {
                AccountState::Linked => "linked",
                AccountState::Linking => "linking",
                AccountState::Unlinked => "unlinked",
            }
            .to_owned(),
            unread: view.account_unread(row.caps.id),
        })
        .collect();
    Reply::Status {
        version: CONTROL_VERSION,
        accounts,
        unread: view.unread_total(),
    }
}

fn row_count(limit: Option<u32>) -> usize {
    limit.unwrap_or(DEFAULT_ROWS).min(MAX_ROWS) as usize
}

fn no_account() -> Reply {
    Reply::error(
        ErrorCode::NotFound,
        "No such account. The status command lists the accounts.",
    )
}

fn chats(view: &View<'_>, account: Option<&str>, limit: Option<u32>) -> Reply {
    let account = match account {
        Some(key) => match ProtocolId::from_key(key) {
            Some(id) => Some(id),
            None => return no_account(),
        },
        None => None,
    };
    let chats = view
        .control_chats()
        .into_iter()
        .filter(|row| account.is_none_or(|id| row.protocol == id))
        .take(row_count(limit))
        .map(|row| chat_info(view, row))
        .collect();
    Reply::Chats { chats }
}

fn chat_info(view: &View<'_>, row: &Conversation) -> ChatInfo {
    ChatInfo {
        account: row.protocol.key(),
        id: row.id.clone(),
        title: row.title.clone(),
        preview: row.preview.clone(),
        unread: row.unread,
        muted: view.chat_mute(row.protocol, &row.id).is_muted(),
        group: row.is_group,
        last_at: row.last_at,
    }
}

fn messages(view: &View<'_>, account: &str, chat: &str, limit: Option<u32>) -> Reply {
    let Some(protocol) = ProtocolId::from_key(account) else {
        return no_account();
    };
    let Some(row) = view
        .control_chats()
        .into_iter()
        .find(|row| row.protocol == protocol && row.id == chat)
    else {
        return Reply::error(
            ErrorCode::NotFound,
            "No such chat. The chats command lists the chats.",
        );
    };
    if row.has_topics {
        return Reply::error(
            ErrorCode::Unsupported,
            "This chat has topics. This version reads no topic.",
        );
    }
    let Some(rows) = view.control_messages(protocol, chat) else {
        return Reply::Messages {
            loaded: false,
            messages: Vec::new(),
        };
    };
    let skip = rows.len().saturating_sub(row_count(limit));
    Reply::Messages {
        loaded: true,
        messages: rows[skip..]
            .iter()
            .map(|row| message_info(row, view.sender_name(row)))
            .collect(),
    }
}

fn message_info(row: &ChatMessage, sender: &str) -> MessageInfo {
    let media = if row.video.is_some() {
        Some("video")
    } else if row.photo.is_some() {
        Some("photo")
    } else if row.audio.is_some() {
        Some("audio")
    } else if row.file.is_some() {
        Some("file")
    } else {
        None
    };
    let delivery = row.outbound.then_some(match row.delivery {
        Delivery::Pending => "sending",
        Delivery::Sent => "sent",
        Delivery::Read => "read",
        Delivery::Failed => "not sent",
    });
    MessageInfo {
        id: row.id.clone(),
        sender_id: row.sender_id.as_ref().map(|id| id.as_str().to_owned()),
        sender: sender.to_owned(),
        text: row.body.clone(),
        outbound: row.outbound,
        sent_at: row.sent_at,
        edited: row.edited,
        delivery: delivery.map(str::to_owned),
        reply_to: row.reply_to.clone(),
        media: media.map(str::to_owned),
    }
}

/// One request that waits for the frontend.
pub struct Pending {
    pub command: Command,
    pub replier: Replier,
}

impl std::fmt::Debug for Pending {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pending")
            .field("command", &self.command)
            .finish_non_exhaustive()
    }
}

/// Sends the reply of one request. It can move to another thread. A
/// replier that is dropped with no reply gives the client
/// [`ErrorCode::Timeout`].
pub struct Replier {
    reply: SyncSender<Reply>,
}

impl Replier {
    /// A replier and the receiver of its reply. A test of a frontend uses
    /// it too.
    #[must_use]
    pub fn channel() -> (Self, mpsc::Receiver<Reply>) {
        let (reply, receive) = mpsc::sync_channel(1);
        (Self { reply }, receive)
    }

    /// Answer the request. A client that already left gets nothing.
    pub fn send(self, reply: Reply) {
        let _ = self.reply.try_send(reply);
    }
}

/// The requests that wait, and the wake of the frontend.
struct Queue {
    pending: Mutex<Vec<Pending>>,
    /// Wakes the frontend. Empty until the window exists.
    wake: Mutex<Option<Box<dyn Fn() + Send>>>,
    /// Connections that a thread serves now.
    live: AtomicUsize,
}

impl Queue {
    fn push(&self, pending: Pending) {
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(pending);
        let wake = self.wake.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(wake) = wake.as_ref() {
            wake();
        }
    }
}

/// The listener for this process. The accept loop runs on its own thread,
/// and each connection has a thread of its own.
pub struct ControlListener {
    queue: Arc<Queue>,
}

impl std::fmt::Debug for ControlListener {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ControlListener").finish_non_exhaustive()
    }
}

impl ControlListener {
    /// Bind the endpoint and start the accept loop. Call it only while this
    /// process holds the instance lock: that is what makes a leftover
    /// socket stale.
    ///
    /// # Errors
    ///
    /// The endpoint is already in use, or it could not be created.
    pub fn spawn(lock_path: &Path) -> io::Result<Self> {
        let endpoint = Endpoint::beside(lock_path, CONTROL_FILE_NAME);
        let listener = transport::bind(&endpoint)?;
        let queue = Arc::new(Queue {
            pending: Mutex::new(Vec::new()),
            wake: Mutex::new(None),
            live: AtomicUsize::new(0),
        });
        let thread_queue = Arc::clone(&queue);
        let spawned = thread::Builder::new()
            .name("thinwire-control".into())
            .spawn(move || {
                transport::serve(listener, move |stream| accept(stream, &thread_queue));
            });
        if let Err(error) = spawned {
            tracing::warn!(%error, "the control listener thread did not start");
            let _ = transport::release_after_failed_start(&endpoint);
            return Err(error);
        }
        Ok(Self { queue })
    }

    /// Wake the frontend when a request arrives. The callback must not
    /// block and must not call back into this listener.
    pub fn set_wake(&self, wake: impl Fn() + Send + 'static) {
        let mut slot = self
            .queue
            .wake
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *slot = Some(Box::new(wake));
        let waiting = !self
            .queue
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty();
        if waiting && let Some(wake) = slot.as_ref() {
            wake();
        }
    }

    /// The requests that arrived since the last call, oldest first.
    #[must_use]
    pub fn take(&self) -> Vec<Pending> {
        std::mem::take(
            &mut *self
                .queue
                .pending
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        )
    }
}

/// Serve one connection on its own thread. Over the limit, close it.
fn accept(stream: transport::Stream, queue: &Arc<Queue>) {
    if queue.live.fetch_add(1, Ordering::AcqRel) >= MAX_CONNECTIONS {
        queue.live.fetch_sub(1, Ordering::AcqRel);
        return;
    }
    let thread_queue = Arc::clone(queue);
    let spawned = thread::Builder::new()
        .name("thinwire-control-client".into())
        .spawn(move || {
            let mut stream = stream;
            serve_one(&mut stream, &thread_queue);
            thread_queue.live.fetch_sub(1, Ordering::AcqRel);
        });
    if spawned.is_err() {
        queue.live.fetch_sub(1, Ordering::AcqRel);
    }
}

fn serve_one(stream: &mut (impl Read + Write), queue: &Queue) {
    let line = read_line(stream, REQUEST_LIMIT, Instant::now() + REQUEST_TIME);
    let reply = match parse_request(&line) {
        Ok(command) => {
            tracing::debug!(command = command.name(), "control request");
            let sends = matches!(command, Command::Send { .. });
            let (replier, receive) = Replier::channel();
            queue.push(Pending { command, replier });
            match receive.recv_timeout(ANSWER_TIME) {
                Ok(reply) => reply,
                Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) if sends => {
                    Reply::send_unknown()
                }
                Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => {
                    Reply::error(ErrorCode::Timeout, "thinwire did not answer in time.")
                }
            }
        }
        Err(reply) => reply,
    };
    let Ok(mut bytes) = serde_json::to_vec(&reply) else {
        return;
    };
    bytes.push(b'\n');
    let _ = write_all_bounded(stream, &bytes, Instant::now() + WRITE_TIME);
}

/// The command of one request line, or the error reply for it.
fn parse_request(line: &[u8]) -> Result<Command, Reply> {
    let bad = || Reply::error(ErrorCode::BadRequest, "The line is not a thinwire request.");
    let value: serde_json::Value = serde_json::from_slice(line).map_err(|_| bad())?;
    let version = value.get("version").and_then(serde_json::Value::as_u64);
    if version != Some(u64::from(CONTROL_VERSION)) {
        return Err(Reply::error(
            ErrorCode::Version,
            format!(
                "This thinwire has control version {CONTROL_VERSION}. Use the thinwire program of the app that runs."
            ),
        ));
    }
    serde_json::from_value::<Request>(value)
        .map(|request| request.command)
        .map_err(|_| bad())
}

/// Read up to the first line end, `limit` bytes, or `deadline`. The result
/// has no line end. A line that is too long comes back cut, and is then
/// not valid JSON.
fn read_line(stream: &mut impl Read, limit: usize, deadline: Instant) -> Vec<u8> {
    let mut line = Vec::new();
    let mut buf = [0u8; 64 * 1024];
    while line.len() < limit && Instant::now() < deadline {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(read) => {
                if let Some(end) = buf[..read].iter().position(|byte| *byte == b'\n') {
                    line.extend_from_slice(&buf[..end]);
                    break;
                }
                line.extend_from_slice(&buf[..read]);
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error)
                if error.kind() == ErrorKind::WouldBlock || error.kind() == ErrorKind::TimedOut =>
            {
                if !pause_until(deadline) {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    line.truncate(limit);
    line
}

/// Why [`ask`] has no reply.
#[derive(Debug)]
pub enum AskError {
    /// No thinwire listens at this lock path.
    NotRunning(io::Error),
    /// The connection ended before the reply was complete.
    Io(io::Error),
    /// The reply is not a reply line of this version.
    BadReply,
}

impl std::fmt::Display for AskError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotRunning(_) => f.write_str("thinwire does not run. Start the app first."),
            Self::Io(_) => f.write_str("The connection to thinwire ended before its reply."),
            Self::BadReply => f.write_str(
                "The reply is not a reply of this version. Use the thinwire program of the app that runs.",
            ),
        }
    }
}

impl std::error::Error for AskError {}

/// Send `command` to the thinwire that holds `lock_path` and read its
/// reply.
///
/// # Errors
///
/// No app listens, the connection ended, or the reply cannot be read.
pub fn ask(lock_path: &Path, command: &Command) -> Result<Reply, AskError> {
    let endpoint = Endpoint::beside(lock_path, CONTROL_FILE_NAME);
    let mut stream = transport::connect(&endpoint, REQUEST_TIME).map_err(AskError::NotRunning)?;
    let request = Request {
        version: CONTROL_VERSION,
        command: command.clone(),
    };
    let mut bytes = serde_json::to_vec(&request).map_err(|_| AskError::BadReply)?;
    bytes.push(b'\n');
    write_all_bounded(&mut stream, &bytes, Instant::now() + REQUEST_TIME).map_err(AskError::Io)?;
    let deadline = Instant::now() + REQUEST_TIME + ANSWER_TIME + WRITE_TIME;
    let line = read_line(&mut stream, REPLY_LIMIT, deadline);
    if line.is_empty() {
        return Err(AskError::Io(io::Error::new(
            ErrorKind::UnexpectedEof,
            "no reply line",
        )));
    }
    serde_json::from_slice(&line).map_err(|_| AskError::BadReply)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::demo::Scenario;
    use crate::{Core, Intent};

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("runtime")
    }

    /// A demo core with the endpoint on.
    fn demo(runtime: &tokio::runtime::Runtime, scenario: Scenario) -> Core {
        let mut core = scenario.build(runtime.handle());
        core.dispatch(Intent::SetLocalControl(true));
        core
    }

    fn chats_of(reply: Reply) -> Vec<ChatInfo> {
        match reply {
            Reply::Chats { chats } => chats,
            other => panic!("not a chat list: {other:?}"),
        }
    }

    fn code_of(reply: &Reply) -> Option<ErrorCode> {
        match reply {
            Reply::Error { code, .. } => Some(*code),
            _ => None,
        }
    }

    /// ADR 0018: a send needs the endpoint and the send switch. The window
    /// switch does not give it.
    #[test]
    fn a_send_needs_its_own_switch() {
        let runtime = runtime();
        let mut core = Scenario::LongChat.build(runtime.handle());
        let ask = |core: &mut Core| {
            let (replier, reply) = Replier::channel();
            core.control_send("telegram", "no-such-chat", "hi", replier);
            code_of(&reply.try_recv().expect("a reply"))
        };
        core.dispatch(Intent::SetLocalControlSend(true));
        assert_eq!(ask(&mut core), Some(ErrorCode::Off));
        core.dispatch(Intent::SetLocalControl(true));
        core.dispatch(Intent::SetLocalControlUi(true));
        core.dispatch(Intent::SetLocalControlSend(false));
        assert_eq!(ask(&mut core), Some(ErrorCode::SendOff));
        core.dispatch(Intent::SetLocalControlSend(true));
        assert_eq!(
            ask(&mut core),
            Some(ErrorCode::NotFound),
            "the core took it"
        );
    }

    /// The whole way through the core: the request goes to the adapter, and
    /// its answer comes back as the reply.
    #[test]
    fn a_send_reaches_the_adapter_and_gets_its_answer() {
        let runtime = runtime();
        let mut core = demo(&runtime, Scenario::LongChat);
        core.dispatch(Intent::SetLocalControlSend(true));
        let chat = chats_of(answer(
            &core.view(),
            &Command::Chats {
                account: Some("telegram".into()),
                limit: None,
            },
        ))
        .into_iter()
        .next()
        .expect("a chat");
        let (replier, reply) = Replier::channel();
        core.control_send(&chat.account, &chat.id, "hello", replier);
        let deadline = Instant::now() + Duration::from_secs(5);
        let reply = loop {
            core.pump();
            if let Ok(reply) = reply.try_recv() {
                break reply;
            }
            assert!(Instant::now() < deadline, "no answer");
            thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(reply, Reply::Done);
    }

    #[test]
    fn a_send_line_parses_and_its_debug_has_no_text() {
        let line = br#"{"version":1,"command":"send","account":"telegram","chat":"42","text":"secret words"}"#;
        let command = parse_request(line).expect("parsed");
        assert_eq!(
            command,
            Command::Send {
                account: "telegram".into(),
                chat: "42".into(),
                text: "secret words".into(),
            }
        );
        assert!(!format!("{command:?}").contains("secret"));
    }

    #[test]
    fn every_request_is_refused_while_the_switch_is_off() {
        let runtime = runtime();
        let core = Scenario::LongChat.build(runtime.handle());
        for command in [
            Command::Status,
            Command::Chats {
                account: None,
                limit: None,
            },
            Command::Messages {
                account: "telegram".into(),
                chat: "x".into(),
                limit: None,
            },
            Command::Screenshot,
            Command::UiTree,
            Command::UiKey {
                key: "Enter".into(),
                modifiers: Vec::new(),
            },
        ] {
            let reply = answer(&core.view(), &command);
            assert_eq!(code_of(&reply), Some(ErrorCode::Off), "{command:?}");
        }
    }

    /// ADR 0017: a window request needs both switches. The window switch
    /// alone does nothing, and the core has no window to act on.
    #[test]
    fn a_window_request_needs_the_second_switch() {
        let runtime = runtime();
        let mut core = Scenario::LongChat.build(runtime.handle());
        let click = Command::UiClick {
            target: Target {
                name: Some("Send".into()),
                ..Target::default()
            },
            button: None,
        };
        assert!(click.is_window() && !Command::Screenshot.is_window());
        core.dispatch(Intent::SetLocalControlUi(true));
        assert_eq!(
            code_of(&answer(&core.view(), &click)),
            Some(ErrorCode::Off),
            "the window switch alone opens nothing"
        );
        core.dispatch(Intent::SetLocalControl(true));
        core.dispatch(Intent::SetLocalControlUi(false));
        assert_eq!(
            code_of(&answer(&core.view(), &click)),
            Some(ErrorCode::WindowOff)
        );
        assert!(
            matches!(answer(&core.view(), &Command::Status), Reply::Status { .. }),
            "reads still work"
        );
        core.dispatch(Intent::SetLocalControlUi(true));
        assert_eq!(
            code_of(&answer(&core.view(), &click)),
            Some(ErrorCode::Unsupported),
            "the window answers it, not the core"
        );
    }

    #[test]
    fn a_window_request_line_parses_and_its_debug_has_no_text() {
        let line = br#"{"version":1,"command":"ui_type","text":"secret words","name":"Message","index":1}"#;
        let command = parse_request(line).expect("parsed");
        assert_eq!(
            command,
            Command::UiType {
                text: "secret words".into(),
                target: Target {
                    id: None,
                    name: Some("Message".into()),
                    index: Some(1),
                },
            }
        );
        let shown = format!("{command:?}");
        assert!(
            !shown.contains("secret") && !shown.contains("Message"),
            "{shown}"
        );
        let scroll =
            parse_request(br#"{"version":1,"command":"ui_scroll","dy":-300}"#).expect("parsed");
        assert_eq!(
            scroll,
            Command::UiScroll {
                target: Target::default(),
                dx: 0,
                dy: -300,
            }
        );
        let tree = Reply::UiTree {
            widgets: vec![WidgetInfo {
                id: 7,
                role: "Button".into(),
                name: "Ada Park".into(),
                value: None,
                x: 0.0,
                y: 0.0,
                width: 1.0,
                height: 1.0,
                focused: false,
                disabled: false,
                actions: vec!["click".into()],
            }],
        };
        assert!(!format!("{tree:?}").contains("Ada"));
    }

    #[test]
    fn status_lists_the_accounts_of_the_sidebar() {
        let runtime = runtime();
        let core = demo(&runtime, Scenario::SeveralProtocols);
        let Reply::Status {
            version, accounts, ..
        } = answer(&core.view(), &Command::Status)
        else {
            panic!("not a status");
        };
        assert_eq!(version, CONTROL_VERSION);
        assert!(
            accounts
                .iter()
                .any(|row| row.account == "telegram" && row.state == "linked"),
            "the demo Telegram account is linked"
        );
    }

    #[test]
    fn chats_are_the_list_of_every_account_and_messages_read_the_loaded_thread() {
        let runtime = runtime();
        let core = demo(&runtime, Scenario::LongChat);
        let all = chats_of(answer(
            &core.view(),
            &Command::Chats {
                account: None,
                limit: None,
            },
        ));
        assert!(!all.is_empty());
        let one = chats_of(answer(
            &core.view(),
            &Command::Chats {
                account: None,
                limit: Some(1),
            },
        ));
        assert_eq!(one.len(), 1);
        assert!(one[0] == all[0], "the limit keeps the newest chats");

        let open = core.view().pane.conversation.clone().expect("an open chat");
        let account = core.view().pane.protocol.key();
        let shown = core.view().selected_messages().len();
        assert!(shown > 2);
        let Reply::Messages { loaded, messages } = answer(
            &core.view(),
            &Command::Messages {
                account: account.clone(),
                chat: open.clone(),
                limit: Some(2),
            },
        ) else {
            panic!("not messages");
        };
        assert!(loaded);
        assert_eq!(messages.len(), 2);
        let view = core.view();
        for info in &messages {
            let rows = view.selected_messages();
            let row = rows.iter().find(|row| row.id == info.id).expect("the row");
            assert_eq!(info.sender_id.is_none(), info.outbound);
            assert_eq!(
                info.sender_id.as_deref(),
                row.sender_id
                    .as_ref()
                    .map(thinwire_protocol::UserId::as_str)
            );
            assert_eq!(info.sender, view.sender_name(row));
        }
        let newest = core
            .view()
            .selected_messages()
            .last()
            .expect("a message")
            .id
            .clone();
        assert_eq!(
            messages[1].id, newest,
            "the limit keeps the newest messages"
        );

        // A chat that the core has no page of: the reply says so.
        let other = all.iter().find(|row| {
            row.id != open
                && core
                    .view()
                    .control_messages(ProtocolId::from_key(&row.account).expect("key"), &row.id)
                    .is_none()
        });
        if let Some(other) = other {
            let reply = answer(
                &core.view(),
                &Command::Messages {
                    account: other.account.clone(),
                    chat: other.id.clone(),
                    limit: None,
                },
            );
            assert_eq!(
                reply,
                Reply::Messages {
                    loaded: false,
                    messages: Vec::new()
                }
            );
        }
    }

    #[test]
    fn an_unknown_account_or_chat_is_not_found() {
        let runtime = runtime();
        let core = demo(&runtime, Scenario::LongChat);
        let reply = answer(
            &core.view(),
            &Command::Chats {
                account: Some("icq".into()),
                limit: None,
            },
        );
        assert_eq!(code_of(&reply), Some(ErrorCode::NotFound));
        let reply = answer(
            &core.view(),
            &Command::Messages {
                account: "telegram".into(),
                chat: "no-such-chat".into(),
                limit: None,
            },
        );
        assert_eq!(code_of(&reply), Some(ErrorCode::NotFound));
    }

    /// A request reads only: the selection, the unread counts, and the
    /// adapter commands stay as they were.
    #[test]
    fn a_request_changes_nothing() {
        let runtime = runtime();
        let core = demo(&runtime, Scenario::MutedInbox);
        let before: Vec<(String, u32)> = core
            .view()
            .control_chats()
            .iter()
            .map(|row| (row.id.clone(), row.unread))
            .collect();
        let pane = core.view().pane.conversation.clone();
        for row in chats_of(answer(
            &core.view(),
            &Command::Chats {
                account: None,
                limit: None,
            },
        )) {
            let _ = answer(
                &core.view(),
                &Command::Messages {
                    account: row.account,
                    chat: row.id,
                    limit: None,
                },
            );
        }
        let after: Vec<(String, u32)> = core
            .view()
            .control_chats()
            .iter()
            .map(|row| (row.id.clone(), row.unread))
            .collect();
        assert_eq!(before, after);
        assert_eq!(core.view().pane.conversation, pane);
    }

    #[test]
    fn a_request_line_has_the_version_and_the_command() {
        let request = Request {
            version: CONTROL_VERSION,
            command: Command::Messages {
                account: "telegram".into(),
                chat: "42".into(),
                limit: Some(5),
            },
        };
        let line = serde_json::to_string(&request).expect("json");
        assert_eq!(
            line,
            r#"{"version":1,"command":"messages","account":"telegram","chat":"42","limit":5}"#
        );
        assert_eq!(parse_request(line.as_bytes()).ok(), Some(request.command));
        assert_eq!(
            parse_request(br#"{"version":1,"command":"status"}"#).ok(),
            Some(Command::Status)
        );
    }

    #[test]
    fn a_bad_line_and_another_version_are_refused() {
        let code = |line: &[u8]| parse_request(line).err().as_ref().and_then(code_of);
        assert_eq!(code(b"show"), Some(ErrorCode::BadRequest));
        assert_eq!(code(b""), Some(ErrorCode::BadRequest));
        assert_eq!(
            code(br#"{"version":1,"command":"send","text":"x"}"#),
            Some(ErrorCode::BadRequest),
            "no request sends a message"
        );
        assert_eq!(
            code(br#"{"version":2,"command":"status"}"#),
            Some(ErrorCode::Version)
        );
        assert_eq!(code(br#"{"command":"status"}"#), Some(ErrorCode::Version));
    }

    #[test]
    fn debug_shows_no_user_data() {
        let command = Command::Messages {
            account: "telegram".into(),
            chat: "secret-chat-id".into(),
            limit: None,
        };
        let text = format!("{command:?}");
        assert!(text.contains("messages"), "{text}");
        assert!(!text.contains("secret-chat-id"), "{text}");

        let reply = Reply::Chats {
            chats: vec![ChatInfo {
                account: "telegram".into(),
                id: "secret-chat-id".into(),
                title: "Ada Park".into(),
                preview: "the door code is 4711".into(),
                unread: 1,
                muted: false,
                group: false,
                last_at: 0,
            }],
        };
        let text = format!("{reply:?}");
        for secret in ["secret-chat-id", "Ada", "4711"] {
            assert!(!text.contains(secret), "{text}");
        }
        let reply = Reply::Messages {
            loaded: true,
            messages: vec![MessageInfo {
                id: "1".into(),
                sender_id: Some("telegram:777".into()),
                sender: "Ada Park".into(),
                text: "the door code is 4711".into(),
                outbound: false,
                sent_at: 0,
                edited: false,
                delivery: None,
                reply_to: None,
                media: None,
            }],
        };
        let text = format!("{reply:?}");
        for secret in ["777", "Ada", "4711"] {
            assert!(!text.contains(secret), "{text}");
        }
    }

    fn scratch(name: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos());
        std::env::temp_dir()
            .join(format!("tw-ctl-{name}-{}-{nanos}", std::process::id()))
            .join("instance.lock")
    }

    /// Answer each request as a frontend does, until `count` are done.
    fn serve(listener: &ControlListener, count: usize, reply: impl Fn(&Command) -> Option<Reply>) {
        let mut done = 0;
        let deadline = Instant::now() + Duration::from_secs(5);
        while done < count && Instant::now() < deadline {
            for pending in listener.take() {
                done += 1;
                if let Some(reply) = reply(&pending.command) {
                    pending.replier.send(reply);
                }
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_request_crosses_the_socket_and_its_reply_comes_back() {
        use std::os::unix::fs::PermissionsExt;

        let path = scratch("round");
        std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
        let listener = ControlListener::spawn(&path).expect("listen");
        let socket = path.with_file_name(CONTROL_FILE_NAME);
        let mode = std::fs::metadata(&socket)
            .expect("socket")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "only this user opens the socket");

        // A reply larger than one socket buffer, as a picture is.
        let large = "A".repeat(3 * 1024 * 1024);
        let sent = large.clone();
        let client_path = path.clone();
        let client = thread::spawn(move || ask(&client_path, &Command::Screenshot));
        serve(&listener, 1, |command| {
            assert_eq!(command, &Command::Screenshot);
            Some(Reply::Screenshot {
                width: 2,
                height: 1,
                pixels_per_point: 1.5,
                png_base64: sent.clone(),
            })
        });
        let reply = client.join().expect("client").expect("reply");
        assert_eq!(
            reply,
            Reply::Screenshot {
                width: 2,
                height: 1,
                pixels_per_point: 1.5,
                png_base64: large,
            }
        );
        let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
    }

    #[cfg(unix)]
    #[test]
    fn a_bad_line_gets_an_error_and_does_not_reach_the_frontend() {
        use std::os::unix::net::UnixStream;

        let path = scratch("bad");
        std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
        let listener = ControlListener::spawn(&path).expect("listen");
        let mut client =
            UnixStream::connect(path.with_file_name(CONTROL_FILE_NAME)).expect("connect");
        client.write_all(b"show\n").expect("write");
        let mut line = String::new();
        client.read_to_string(&mut line).expect("read");
        let reply: Reply = serde_json::from_str(line.trim_end()).expect("a reply line");
        assert_eq!(code_of(&reply), Some(ErrorCode::BadRequest));
        assert!(listener.take().is_empty());
        let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
    }

    #[test]
    fn no_thinwire_at_the_path_is_not_running() {
        let path = scratch("none");
        assert!(matches!(
            ask(&path, &Command::Status),
            Err(AskError::NotRunning(_))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn a_request_that_arrives_before_the_window_still_wakes_it() {
        use std::sync::atomic::AtomicBool;

        let path = scratch("wake");
        std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
        let listener = ControlListener::spawn(&path).expect("listen");
        let client_path = path.clone();
        let client = thread::spawn(move || ask(&client_path, &Command::Status));
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut waiting = Vec::new();
        while waiting.is_empty() && Instant::now() < deadline {
            waiting = listener.take();
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(waiting.len(), 1);
        // Put it back as the listener had it, then register the wake.
        listener
            .queue
            .pending
            .lock()
            .expect("queue")
            .append(&mut waiting);
        let woke = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&woke);
        listener.set_wake(move || flag.store(true, Ordering::Release));
        assert!(woke.load(Ordering::Acquire));
        for pending in listener.take() {
            pending.replier.send(Reply::off());
        }
        let reply = client.join().expect("client").expect("reply");
        assert_eq!(code_of(&reply), Some(ErrorCode::Off));
        let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
    }
}
