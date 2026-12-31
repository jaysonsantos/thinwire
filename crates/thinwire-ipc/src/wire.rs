//! The lines of the wire protocol.
//!
//! `Debug` of a command, an event, a chat, or a message shows its name only.
//! Chat ids hold phone numbers, and bodies hold message text. A log line of
//! a wire value can thus never show user data.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::SecretText;

/// Version of the wire protocol. The app refuses a helper with another
/// version.
///
/// Version 2 adds [`WireCommand::RetryStoreKey`] and
/// [`WireEvent::StoreAccess`]. Version 3 adds [`WireCommand::SendMedia`],
/// [`WireMessage::photo`], and `store_cursor` on `load_older_messages`,
/// `history_loaded`, and `older_history_loaded`. `runs` on that cursor names
/// the shown message each unreadable stretch sits older than. Version 4
/// adds [`WireMessage::audio`], [`WireCommand::DownloadVoice`],
/// [`WireEvent::VoiceReady`], and [`WireEvent::VoiceFailed`]. Version 5 adds
/// [`WireEvent::Avatar`]. Version 6 adds the message menu:
/// `reply_to` on [`WireCommand::SendText`], [`WireCommand::DeleteMessage`],
/// [`WireCommand::React`], [`WireMessage::reactions`],
/// [`WireMessage::reply_to`], and [`WireEvent::Reactions`]. Version 7 adds
/// [`WireMessage::mentions`]. Version 8 adds [`WireCommand::Unlink`].
/// Version 9 adds [`WireMessage::video`], [`WireCommand::DownloadVideo`],
/// [`WireEvent::VideoReady`], and [`WireEvent::VideoFailed`]. Version 10 adds
/// [`WireMessage::file`], [`WireCommand::DownloadDocument`],
/// [`WireEvent::FileReady`], and [`WireEvent::FileFailed`]. Version 11 adds
/// [`WireCommand::MarkRead`]. Version 12 adds
/// [`WireCommand::SetAutoDownload`]. Version 13 adds
/// [`WireReaction::names`]. Version 14 adds [`WireMessage::reply_quote`].
/// Version 15 adds [`WireMessage::link_preview`]. Version 16 adds
/// [`WireCommand::ForwardMessages`]. Version 17 adds [`WireVideo::gif`].
/// Version 18 adds calls: [`WireCommand::StartCall`] and the call commands
/// after it, [`WireEvent::Call`], [`AppLine::CallMedia`], and
/// [`HelperLine::CallMedia`]. An older peer cannot read those lines.
/// Version 19 adds [`WireMessage::sender_id`] and [`WireEvent::User`].
/// Version 20 moves the sender names from [`WireMessage`] and [`WireQuote`]
/// to [`WireUser::name`], and adds [`WireEvent::ConversationMoved`].
/// Version 21 adds [`WireCommand::LoadChatPicture`].
/// Version 22 adds [`WireMessage::mentions_me`].
/// Version 23 adds [`WireCommand::SearchMessages`] and
/// [`WireEvent::MessagesFound`].
pub const PROTOCOL_VERSION: u32 = 23;

/// One unreadable stretch on a history page.
///
/// `after_id` is the shown message the stretch sits older than. Absent means
/// the stretch is newer than every row this page shows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WireHistorySkip {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_id: Option<String>,
    pub skipped: u32,
}

/// Exclusive store position for the next history read, and how many rows
/// this page could not read. `before_ms` is not a shown message id.
/// `skipped` and `runs` ride in this value so the wire adds one field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WireHistoryCursor {
    pub before_ms: u64,
    pub skipped: u32,
    /// The next read starts at `before_ms`. `false`: the count is only a
    /// marker, and the next read still uses the shown message id.
    pub resume: bool,
    /// Where the unreadable rows sit among the rows this page shows.
    /// When `runs` is empty, the core draws one line for `skipped` at the
    /// oldest edge of the page.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub runs: Vec<WireHistorySkip>,
}

/// A protocol that a helper carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum WireProtocol {
    #[serde(rename = "whatsapp")]
    WhatsApp,
    #[serde(rename = "signal")]
    Signal,
}

/// One line from the app to a helper.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum AppLine {
    /// One command. The helper answers `Ack` with the same `id` when its
    /// adapter took the command. The results come as `Event` lines.
    Request {
        id: u64,
        protocol: WireProtocol,
        command: WireCommand,
    },
    /// Sound or a picture of this computer for a call. It gets no `Ack`,
    /// and the helper drops it when the call is over.
    CallMedia { call: u64, media: WireCallMedia },
    /// The app closes. The helper closes its sessions, sends `Stopped`, and
    /// exits. This is not a log out: the session store stays.
    Shutdown,
}

/// One line from a helper to the app.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum HelperLine {
    /// The first line of a helper.
    Hello {
        protocol_version: u32,
        helper_version: String,
        protocols: Vec<WireProtocol>,
    },
    /// The helper cannot run. It exits after this line, and it sends no
    /// `Hello`. The app does not start it again by itself.
    Refused { reason: HelperRefusal },
    /// The adapter took the request with this id.
    Ack { id: u64 },
    /// One adapter event.
    Event {
        protocol: WireProtocol,
        event: WireEvent,
    },
    /// Sound or a picture of the other side of a call.
    CallMedia { call: u64, media: WireCallMedia },
    /// Every session of this protocol closed after `Shutdown`.
    Stopped { protocol: WireProtocol },
}

/// Why a helper refused to run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HelperRefusal {
    /// Another helper process holds the lock of the session store.
    SessionInUse,
    /// The helper found no place for its session store.
    NoDataDir,
    /// The helper program was built with no client for its protocol.
    NoClient,
}

/// A command for the adapter in the helper. It is a wire copy of the
/// `AdapterCommand` variants that a helper protocol uses.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "name", rename_all = "snake_case", deny_unknown_fields)]
pub enum WireCommand {
    Connect,
    /// End the session of this run. The session store stays on disk.
    Disconnect,
    /// The user unlinks the account. The helper asks the service to remove
    /// this device, ends the session, and deletes its session store. It
    /// answers with the account state `Unlinked`.
    Unlink,
    LoadChats,
    OpenChat {
        conversation_id: String,
    },
    LoadOlderMessages {
        conversation_id: String,
        before_message_id: String,
        /// Exclusive store timestamp. `None` reads before `before_message_id`.
        #[serde(default)]
        store_cursor: Option<u64>,
    },
    SendText {
        conversation_id: String,
        body: String,
        request: u64,
        /// The id of the message this one replies to.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reply_to: Option<String>,
    },
    /// Delete one message. `for_everyone` removes an own message for every
    /// member of the chat.
    DeleteMessage {
        conversation_id: String,
        message_id: String,
        for_everyone: bool,
    },
    /// Add or remove the reaction `emoji` of this account on one message.
    React {
        conversation_id: String,
        message_id: String,
        emoji: String,
        add: bool,
    },
    ResendMessage {
        conversation_id: String,
        message_id: String,
        request: u64,
    },
    /// Send photos and videos with the text as the caption. The helper reads
    /// each file from its path: the bytes do not cross the pipe.
    SendMedia {
        conversation_id: String,
        files: Vec<WireFile>,
        caption: String,
        request: u64,
    },
    /// The chat the user now looks at. `None`: the user left every chat.
    ViewChat {
        conversation_id: Option<String>,
    },
    /// Mark every message of one chat read, also when it is not open. The
    /// helper sends the new row of the chat.
    MarkRead {
        conversation_id: String,
    },
    /// The app shows this chat: get its picture when the helper has none or
    /// an old one (version 21). The answer is [`WireEvent::Avatar`].
    LoadChatPicture {
        conversation_id: String,
    },
    /// Send copies of messages of one chat to another chat of the same
    /// account, with their media. The helper sends a notice when it is
    /// done, or `CommandFailed`.
    ForwardMessages {
        from_conversation_id: String,
        message_ids: Vec<String>,
        to_conversation_id: String,
    },
    /// Photos download by themselves also for a chat that is not open
    /// (`on`), or only for the open chat. The app sends it again after a
    /// restart of the helper.
    SetAutoDownload {
        on: bool,
    },
    /// Search the cached message text (#536). `conversation_id` names one
    /// chat, or is `None` for every chat. The helper answers
    /// [`WireEvent::MessagesFound`] with the same `request` number. The
    /// query text crosses the pipe like a message body. No log line has it.
    SearchMessages {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        conversation_id: Option<String>,
        query: String,
        request: u64,
    },
    /// Download the audio `file_id` of [`WireMessage::audio`]. The helper
    /// answers [`WireEvent::VoiceReady`] or [`WireEvent::VoiceFailed`].
    DownloadVoice {
        file_id: i32,
    },
    /// Download the video `file_id` of [`WireMessage::video`]. The helper
    /// answers [`WireEvent::VideoReady`] or [`WireEvent::VideoFailed`].
    DownloadVideo {
        file_id: i32,
    },
    /// Download the document `file_id` of [`WireMessage::file`]. The helper
    /// answers [`WireEvent::FileReady`] or [`WireEvent::FileFailed`].
    DownloadDocument {
        file_id: i32,
    },
    /// The user accepted the full-screen gate of this protocol in the app.
    AcknowledgeGate,
    /// Start pairing. `phone` is the optional number for a pair code. It is
    /// the only place where a phone number crosses the pipe.
    BeginLink {
        generation: u64,
        phone: Option<SecretText>,
    },
    /// Stop a pairing that is not complete.
    CancelLink,
    /// Read the session key again. This is not a new link and it does not
    /// move the store.
    RetryStoreKey,
    /// Call the person of a one-to-one chat. The helper answers with
    /// [`WireEvent::Call`], or with [`WireEvent::CommandFailed`].
    StartCall {
        conversation_id: String,
        video: bool,
    },
    /// Answer the call that rings. `video`: with the camera on.
    AnswerCall {
        call: u64,
        video: bool,
    },
    /// Decline, cancel, or hang up.
    EndCall {
        call: u64,
    },
    SetCallMuted {
        call: u64,
        muted: bool,
    },
    /// Send the camera of this computer, or stop.
    SetCallCamera {
        call: u64,
        on: bool,
    },
}

impl WireCommand {
    /// The name of the command, for logs. It holds no user data.
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Connect => "connect",
            Self::Disconnect => "disconnect",
            Self::Unlink => "unlink",
            Self::LoadChats => "load_chats",
            Self::OpenChat { .. } => "open_chat",
            Self::LoadOlderMessages { .. } => "load_older_messages",
            Self::SendText { .. } => "send_text",
            Self::DeleteMessage { .. } => "delete_message",
            Self::React { .. } => "react",
            Self::ResendMessage { .. } => "resend_message",
            Self::SendMedia { .. } => "send_media",
            Self::ViewChat { .. } => "view_chat",
            Self::MarkRead { .. } => "mark_read",
            Self::LoadChatPicture { .. } => "load_chat_picture",
            Self::ForwardMessages { .. } => "forward_messages",
            Self::SetAutoDownload { .. } => "set_auto_download",
            Self::SearchMessages { .. } => "search_messages",
            Self::DownloadVoice { .. } => "download_voice",
            Self::DownloadVideo { .. } => "download_video",
            Self::DownloadDocument { .. } => "download_document",
            Self::AcknowledgeGate => "acknowledge_gate",
            Self::BeginLink { .. } => "begin_link",
            Self::CancelLink => "cancel_link",
            Self::RetryStoreKey => "retry_store_key",
            Self::StartCall { .. } => "start_call",
            Self::AnswerCall { .. } => "answer_call",
            Self::EndCall { .. } => "end_call",
            Self::SetCallMuted { .. } => "set_call_muted",
            Self::SetCallCamera { .. } => "set_call_camera",
        }
    }

    /// `true` when this command makes the helper read the session key.
    ///
    /// `Connect` and the gate do not. A start with no Signal or WhatsApp
    /// account sends neither of the commands that read the key.
    #[must_use]
    pub const fn reads_session_key(&self) -> bool {
        matches!(self, Self::BeginLink { .. } | Self::RetryStoreKey)
    }

    /// `true` when this command starts the helper process.
    ///
    /// [`Self::RetryStoreKey`] does not. A retry must not start a new link.
    #[must_use]
    pub const fn wakes_helper(&self) -> bool {
        matches!(self, Self::AcknowledgeGate | Self::BeginLink { .. })
    }
}

impl fmt::Debug for WireCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "WireCommand({})", self.kind())
    }
}

/// One file of a media send: a local path and its kind.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WireFile {
    pub path: String,
    pub kind: WireMediaKind,
}

impl fmt::Debug for WireFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "WireFile({:?})", self.kind)
    }
}

/// The kind of a file of a media send.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WireMediaKind {
    Photo,
    Video,
}

/// Live adapter state. A wire copy of `AdapterStatus`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WireStatus {
    Stubbed,
    Connecting,
    Ready,
    Refused,
    Error,
}

/// Link state of the account. A wire copy of `AccountState`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WireAccountState {
    Unlinked,
    Linking,
    Linked,
}

/// Delivery of an outgoing message. A wire copy of `Delivery`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WireDelivery {
    Sent,
    Pending,
    Failed,
}

/// How a message reached the helper. A wire copy of `Arrival`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WireArrival {
    History,
    Live,
}

/// A chat row. The protocol comes from the `Event` line.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WireConversation {
    pub id: String,
    pub title: String,
    pub participant: String,
    pub preview: String,
    pub unread: u32,
    pub order: i64,
    /// Unix seconds of the last message. Zero when unknown.
    pub last_at: i64,
    pub is_group: bool,
    pub writable: bool,
    pub placeholder: bool,
    pub muted: bool,
}

impl fmt::Debug for WireConversation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("WireConversation(<redacted>)")
    }
}

/// A message. The protocol comes from the `Event` line.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WireMessage {
    pub conversation_id: String,
    pub id: String,
    pub body: String,
    pub outbound: bool,
    pub delivery: WireDelivery,
    /// Unix seconds when the message was sent. Zero when unknown.
    pub sent_at: i64,
    pub arrival: WireArrival,
    /// An image of the message, for example a sticker. `None` when the
    /// message has no image, or when the helper did not download it yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub photo: Option<WirePhoto>,
    /// A voice note or an audio file of the message. The audio does not
    /// cross with the message: [`WireCommand::DownloadVoice`] asks for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio: Option<WireAudio>,
    /// A video clip of the message. The file does not cross with the
    /// message: [`WireCommand::DownloadVideo`] asks for it. [`Self::photo`]
    /// is then the first picture of the clip, when the protocol gives one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video: Option<WireVideo>,
    /// A document of the message. The file does not cross with the
    /// message: [`WireCommand::DownloadDocument`] asks for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<WireDocument>,
    /// The reactions on the message.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reactions: Vec<WireReaction>,
    /// The id of the message that this one replies to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
    /// The sender and the text of the message that this one replies to,
    /// as the reply carries them (version 14).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_quote: Option<WireQuote>,
    /// The mentions of people in [`Self::body`], in body order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mentions: Vec<WireMention>,
    /// The preview card of a web link in [`Self::body`], as the sender made
    /// it (version 15).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link_preview: Option<WireLinkPreview>,
    /// The account that sent the message. [`WireEvent::User`] has the name.
    /// Absent for a message of this account (version 19).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender_id: Option<String>,
    /// The message mentions this account, or replies to a message of it
    /// (version 22).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub mentions_me: bool,
}

/// An account that sends messages: a person or a bot. `Debug` shows no
/// id, no name, and no phone number.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WireUser {
    /// The same id as [`WireMessage::sender_id`].
    pub id: String,
    /// The name to show (version 20).
    pub name: String,
    /// The person is not in the address book: the name is their own choice.
    #[serde(default)]
    pub unsaved: bool,
    /// The phone number, ready to show.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phone: Option<String>,
    /// The small picture.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub photo: Option<WirePhoto>,
}

impl fmt::Debug for WireUser {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("WireUser(<redacted>)")
    }
}

/// The preview card of a web link: the title, the text, the site, and a
/// small picture. `Debug` shows no address and no text.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WireLinkPreview {
    /// The address that a click on the card opens.
    pub url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub site_name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// The picture, at most [`Self::MAX_PHOTO_BYTES`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub photo: Option<WirePhoto>,
    /// The page is a video: the card draws a play mark.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_video: bool,
}

impl WireLinkPreview {
    /// The largest picture of a card. A message can also have a photo, and
    /// both must fit in one line.
    pub const MAX_PHOTO_BYTES: usize = 256 * 1024;
}

impl fmt::Debug for WireLinkPreview {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WireLinkPreview")
            .field("photo", &self.photo)
            .field("is_video", &self.is_video)
            .finish_non_exhaustive()
    }
}

/// A mention of a person in a message body. The label is "@" and a name.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WireMention {
    /// First byte of the label in the body.
    pub start: u32,
    /// Byte after the last byte of the label.
    pub end: u32,
    /// The conversation id of the one-to-one chat with that person, when
    /// the helper has that chat.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_id: Option<String>,
}

/// The conversation id can hold a phone number: only the range shows.
impl fmt::Debug for WireMention {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "WireMention({}..{})", self.start, self.end)
    }
}

/// The message that a reply answers, as the reply carries it.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WireQuote {
    /// The person who wrote the replied message. Absent when the helper
    /// knows no sender (version 20).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender_id: Option<String>,
    pub text: String,
}

impl fmt::Debug for WireQuote {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("WireQuote(<redacted>)")
    }
}

/// One emoji on a message, with the number of people who chose it.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WireReaction {
    pub emoji: String,
    pub count: u32,
    /// This account chose it.
    pub mine: bool,
    /// The names of other people who chose it (version 13). This account
    /// is not in the list.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub names: Vec<String>,
}

impl fmt::Debug for WireReaction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "WireReaction({})", self.count)
    }
}

/// The audio of a message. `file_id` is a handle of the helper for this
/// run, not a file of a protocol server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WireAudio {
    /// Zero when the protocol does not say.
    pub duration_secs: u32,
    /// Positive.
    pub file_id: i32,
}

/// The video of a message. `file_id` is a handle of the helper, not a file
/// of a protocol server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WireVideo {
    /// Zero when the protocol does not say.
    pub duration_secs: u32,
    /// Pixel size. Zero when the protocol does not say.
    pub width: u32,
    pub height: u32,
    /// Positive.
    pub file_id: i32,
    /// A video message: a short clip that a person records in the chat. It
    /// plays in its row.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub note: bool,
    /// A GIF: a clip with no sound. It plays in its row again and again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub gif: bool,
}

/// The document of a message. `file_id` is a handle of the helper, not a
/// file of a protocol server. `Debug` shows no name.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WireDocument {
    /// The file name, with no folder. It can be empty.
    pub name: String,
    pub mime: String,
    /// Bytes. Zero when the protocol does not say.
    pub size: u64,
    /// Positive, or zero for a file that the helper does not download.
    pub file_id: i32,
}

impl fmt::Debug for WireDocument {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WireDocument")
            .field("size", &self.size)
            .field("file_id", &self.file_id)
            .finish_non_exhaustive()
    }
}

/// An image of a message, as encoded bytes (WebP, PNG, or JPEG).
///
/// The bytes cross as base64. A line holds 1 MiB at most, so the helper
/// sends only an image of [`WirePhoto::MAX_BYTES`] or less.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WirePhoto {
    pub width: u32,
    pub height: u32,
    #[serde(with = "base64_bytes")]
    pub bytes: Vec<u8>,
}

impl WirePhoto {
    /// The largest image that fits in one line, with room for the rest of
    /// the message. Base64 makes the bytes 4/3 as long.
    pub const MAX_BYTES: usize = 512 * 1024;
}

impl fmt::Debug for WirePhoto {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "WirePhoto({}x{}, {} bytes)",
            self.width,
            self.height,
            self.bytes.len()
        )
    }
}

/// Bytes as one base64 string, not as a JSON array of numbers.
mod base64_bytes {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    use serde::{Deserialize, Deserializer, Serializer};

    pub(super) fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&STANDARD.encode(bytes))
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<u8>, D::Error> {
        let text = String::deserialize(deserializer)?;
        STANDARD.decode(text).map_err(serde::de::Error::custom)
    }
}

impl fmt::Debug for WireMessage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("WireMessage(<redacted>)")
    }
}

/// An event of the adapter in the helper. It is a wire copy of the
/// `AdapterEvent` variants that a helper protocol can send.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "name", rename_all = "snake_case", deny_unknown_fields)]
pub enum WireEvent {
    Status {
        status: WireStatus,
        detail: String,
    },
    Account {
        state: WireAccountState,
    },
    /// The account ended for good: the user removed this device.
    AccountEnded,
    ConversationUpsert {
        conversation: WireConversation,
    },
    ConversationRemoved {
        id: String,
    },
    /// The chat `from` has the id `to` now (version 20).
    ConversationMoved {
        from: String,
        to: String,
    },
    // Boxed: a message is much larger than the other events.
    MessageReceived {
        message: Box<WireMessage>,
    },
    MessageReplaced {
        conversation_id: String,
        old_id: String,
        message: Box<WireMessage>,
    },
    MessageBody {
        conversation_id: String,
        message_id: String,
        body: String,
    },
    MessagesRemoved {
        conversation_id: String,
        message_ids: Vec<String>,
    },
    MessageDelivery {
        conversation_id: String,
        message_id: String,
        delivery: WireDelivery,
    },
    SendAccepted {
        conversation_id: String,
        request: u64,
    },
    SendRejected {
        conversation_id: String,
        request: u64,
    },
    CommandFailed {
        conversation_id: Option<String>,
        detail: String,
    },
    Notice {
        text: String,
    },
    ChatListLoaded,
    HistoryLoaded {
        conversation_id: String,
        /// Set when the first page stopped on unreadable rows.
        #[serde(default)]
        store_cursor: Option<WireHistoryCursor>,
    },
    OlderHistoryLoaded {
        conversation_id: String,
        before_message_id: String,
        more: bool,
        note: Option<String>,
        /// Set when this page skipped rows or must continue from the store.
        #[serde(default)]
        store_cursor: Option<WireHistoryCursor>,
    },
    /// A QR payload of the pairing `generation`.
    Qr {
        code: SecretText,
        generation: u64,
    },
    /// A pair code of the pairing `generation`.
    PairCode {
        code: SecretText,
        generation: u64,
    },
    /// The session key could not be used. This is not an account end.
    /// `KeychainDenied` did not move the store. `WrongKey` did.
    StoreAccess {
        reason: WireStoreAccess,
    },
    /// The audio `file_id` is a local file now. The helper keeps the file
    /// in its own folder. The path is absolute.
    VoiceReady {
        file_id: i32,
        path: String,
    },
    /// The audio `file_id` did not download.
    VoiceFailed {
        file_id: i32,
    },
    /// The video `file_id` is a local file now. The helper keeps the file
    /// in its own folder. The path is absolute.
    VideoReady {
        file_id: i32,
        path: String,
    },
    /// The video `file_id` did not download.
    VideoFailed {
        file_id: i32,
    },
    /// The document `file_id` is a local file now. The helper keeps the
    /// file in its own folder. The path is absolute.
    FileReady {
        file_id: i32,
        path: String,
    },
    /// The document `file_id` did not download.
    FileFailed {
        file_id: i32,
    },
    /// The small picture of the chat `conversation_id`. A photo with no
    /// bytes removes the picture (version 19).
    Avatar {
        conversation_id: String,
        photo: WirePhoto,
    },
    /// A person who sends messages, or a change of that person. It comes
    /// before the first message of that person.
    User {
        user: WireUser,
    },
    /// The reactions of one message now. An empty list has none.
    Reactions {
        conversation_id: String,
        message_id: String,
        reactions: Vec<WireReaction>,
    },
    /// The answer to [`WireCommand::SearchMessages`]: the cached messages
    /// that hold the text, newest first (version 23).
    MessagesFound {
        request: u64,
        results: Vec<WireFoundMessage>,
    },
    /// The state of a call now.
    Call {
        call: WireCall,
    },
}

/// One message that a search found. `Debug` shows no sender and no text.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WireFoundMessage {
    pub conversation_id: String,
    pub message_id: String,
    /// The same id as [`WireMessage::sender_id`]. [`WireEvent::User`] has
    /// the name. Absent for a message of this account.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender_id: Option<String>,
    pub outbound: bool,
    /// Unix seconds when the message was sent. Zero when unknown.
    pub sent_at: i64,
    /// The text or the caption of the message, around the match.
    pub text: String,
}

impl fmt::Debug for WireFoundMessage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WireFoundMessage")
            .field("outbound", &self.outbound)
            .finish_non_exhaustive()
    }
}

/// The state of one call. A wire copy of `CallUpdate`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WireCall {
    pub call: u64,
    pub conversation_id: String,
    pub title: String,
    pub outbound: bool,
    pub video: bool,
    pub phase: WireCallPhase,
    pub muted: bool,
    pub camera: bool,
    pub peer_muted: bool,
    pub peer_camera: bool,
    pub video_asked: bool,
    /// A device of the other person rings.
    pub rings: bool,
}

impl fmt::Debug for WireCall {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "WireCall({}, {:?})", self.call, self.phase)
    }
}

/// A wire copy of `CallPhase` and `CallEnd`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WireCallPhase {
    Ringing,
    Calling,
    Connecting,
    Active,
    HungUp,
    Declined,
    Missed,
    NoAnswer,
    Elsewhere,
    Failed,
}

/// One piece of call media. `Debug` shows its size only.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum WireCallMedia {
    /// 16 kHz mono sound, 16 bits for each sample, little endian.
    Audio {
        #[serde(with = "base64_bytes")]
        pcm: Vec<u8>,
    },
    /// One H.264 access unit in Annex B form.
    Video {
        #[serde(with = "base64_bytes")]
        data: Vec<u8>,
        timestamp: u32,
        keyframe: bool,
        /// Quarter turns clockwise that make the picture upright, 0 to 3.
        orientation: u8,
    },
    /// The receiver needs a keyframe of this side's camera.
    KeyframeNeeded,
}

impl fmt::Debug for WireCallMedia {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Audio { pcm } => write!(f, "WireCallMedia(audio, {} bytes)", pcm.len()),
            Self::Video { data, .. } => write!(f, "WireCallMedia(video, {} bytes)", data.len()),
            Self::KeyframeNeeded => f.write_str("WireCallMedia(keyframe needed)"),
        }
    }
}

/// Why the helper could not use the session key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WireStoreAccess {
    /// The keychain refused the read. The store stays where it is.
    KeychainDenied,
    /// The encrypted store did not open. The folder was moved aside.
    WrongKey,
}

impl WireEvent {
    /// The name of the event, for logs. It holds no user data.
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Status { .. } => "status",
            Self::Account { .. } => "account",
            Self::AccountEnded => "account_ended",
            Self::ConversationUpsert { .. } => "conversation_upsert",
            Self::ConversationRemoved { .. } => "conversation_removed",
            Self::ConversationMoved { .. } => "conversation_moved",
            Self::MessageReceived { .. } => "message_received",
            Self::MessageReplaced { .. } => "message_replaced",
            Self::MessageBody { .. } => "message_body",
            Self::MessagesRemoved { .. } => "messages_removed",
            Self::MessageDelivery { .. } => "message_delivery",
            Self::SendAccepted { .. } => "send_accepted",
            Self::SendRejected { .. } => "send_rejected",
            Self::CommandFailed { .. } => "command_failed",
            Self::Notice { .. } => "notice",
            Self::ChatListLoaded => "chat_list_loaded",
            Self::HistoryLoaded { .. } => "history_loaded",
            Self::OlderHistoryLoaded { .. } => "older_history_loaded",
            Self::Qr { .. } => "qr",
            Self::PairCode { .. } => "pair_code",
            Self::StoreAccess { .. } => "store_access",
            Self::VoiceReady { .. } => "voice_ready",
            Self::VoiceFailed { .. } => "voice_failed",
            Self::VideoReady { .. } => "video_ready",
            Self::VideoFailed { .. } => "video_failed",
            Self::FileReady { .. } => "file_ready",
            Self::FileFailed { .. } => "file_failed",
            Self::Avatar { .. } => "avatar",
            Self::User { .. } => "person",
            Self::Reactions { .. } => "reactions",
            Self::MessagesFound { .. } => "messages_found",
            Self::Call { .. } => "call",
        }
    }
}

impl fmt::Debug for WireEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "WireEvent({})", self.kind())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{decode, encode};

    /// A phone number, a chat id with a phone number, and a message text.
    const PHONE: &str = "15550100";
    const CHAT: &str = "whatsapp:15550199@s.whatsapp.net";
    const BODY: &str = "wire-body-fixture";

    fn message() -> WireMessage {
        WireMessage {
            conversation_id: CHAT.into(),
            id: "m1".into(),
            body: BODY.into(),
            outbound: false,
            delivery: WireDelivery::Sent,
            sent_at: 1_790_000_000,
            arrival: WireArrival::Live,
            photo: None,
            audio: None,
            video: None,
            file: None,
            reactions: Vec::new(),
            reply_quote: None,
            reply_to: None,
            mentions: Vec::new(),
            link_preview: None,
            sender_id: Some("Ana".into()),
            mentions_me: false,
        }
    }

    /// The line of wire version 15: a link card crosses with its picture.
    /// A message with no card has no key for it. `Debug` shows no address
    /// and no text.
    #[test]
    fn a_link_card_survives_the_wire() {
        let mut with_card = message();
        with_card.link_preview = Some(WireLinkPreview {
            url: "https://example.com/reel/1".into(),
            site_name: "Example".into(),
            title: "card-title-fixture".into(),
            description: String::new(),
            photo: Some(WirePhoto {
                width: 4,
                height: 3,
                bytes: vec![0xff, 0xd8, 0xff],
            }),
            is_video: true,
        });
        let line = HelperLine::Event {
            protocol: WireProtocol::WhatsApp,
            event: WireEvent::MessageReceived {
                message: Box::new(with_card),
            },
        };
        let text = encode(&line).expect("encode");
        assert!(text.contains("\"link_preview\""), "{text}");
        assert!(!text.contains("\"description\""), "{text}");
        assert_eq!(decode::<HelperLine>(text.trim_end()).expect("decode"), line);
        let plain = encode(&HelperLine::Event {
            protocol: WireProtocol::WhatsApp,
            event: WireEvent::MessageReceived {
                message: Box::new(message()),
            },
        })
        .expect("encode");
        assert!(!plain.contains("link_preview"), "{plain}");
        let shown = format!("{line:?}");
        assert!(
            !shown.contains("example.com") && !shown.contains("card-title"),
            "{shown}"
        );
    }

    /// The lines of wire version 23: a search command and its answer. A
    /// search of every chat has no chat key. `Debug` shows no query, no
    /// sender, and no text.
    #[test]
    fn a_search_round_trips_the_wire() {
        let one_chat = AppLine::Request {
            id: 3,
            protocol: WireProtocol::WhatsApp,
            command: WireCommand::SearchMessages {
                conversation_id: Some(CHAT.into()),
                query: "needle-fixture".into(),
                request: 9,
            },
        };
        let text = encode(&one_chat).expect("encode");
        assert!(text.contains("\"search_messages\""), "{text}");
        assert_eq!(
            decode::<AppLine>(text.trim_end()).expect("decode"),
            one_chat
        );
        let shown = format!("{one_chat:?}");
        assert!(!shown.contains("needle-fixture"), "{shown}");
        let every_chat = AppLine::Request {
            id: 4,
            protocol: WireProtocol::WhatsApp,
            command: WireCommand::SearchMessages {
                conversation_id: None,
                query: "needle-fixture".into(),
                request: 10,
            },
        };
        let text = encode(&every_chat).expect("encode");
        assert!(!text.contains("conversation_id"), "{text}");
        assert_eq!(
            decode::<AppLine>(text.trim_end()).expect("decode"),
            every_chat
        );
        let answer = HelperLine::Event {
            protocol: WireProtocol::WhatsApp,
            event: WireEvent::MessagesFound {
                request: 9,
                results: vec![WireFoundMessage {
                    conversation_id: CHAT.into(),
                    message_id: "m1".into(),
                    sender_id: Some("Ana".into()),
                    outbound: false,
                    sent_at: 1_790_000_000,
                    text: BODY.into(),
                }],
            },
        };
        let text = encode(&answer).expect("encode");
        assert_eq!(
            decode::<HelperLine>(text.trim_end()).expect("decode"),
            answer
        );
        let shown = format!("{answer:?}");
        assert!(!shown.contains("Ana") && !shown.contains(BODY), "{shown}");
    }

    /// The lines of wire version 9. A video crosses as a handle with its
    /// length and its size. A message with no video has no key for it, and
    /// a clip that is not a video message or a GIF has no key for that. The download
    /// request and both answers read back. `Debug` shows no path.
    #[test]
    fn a_video_and_its_download_lines_survive_the_wire() {
        const PATH: &str = "/home/ana/video/7.video";
        let mut with_video = message();
        with_video.video = Some(WireVideo {
            duration_secs: 12,
            width: 640,
            height: 360,
            file_id: 7,
            note: false,
            gif: false,
        });
        let text = serde_json::to_string(&with_video).expect("encode");
        assert!(
            text.contains(r#""video":{"duration_secs":12,"width":640,"height":360,"file_id":7}"#),
            "{text}"
        );
        assert_eq!(
            serde_json::from_str::<WireMessage>(&text).expect("decode"),
            with_video
        );
        let mut note = with_video.clone();
        note.video = note.video.map(|video| WireVideo {
            note: true,
            ..video
        });
        let text = serde_json::to_string(&note).expect("encode");
        assert!(text.contains(r#""note":true"#), "{text}");
        assert_eq!(
            serde_json::from_str::<WireMessage>(&text).expect("decode"),
            note
        );
        let mut gif = with_video.clone();
        gif.video = gif.video.map(|video| WireVideo { gif: true, ..video });
        let text = serde_json::to_string(&gif).expect("encode");
        assert!(text.contains(r#""gif":true"#), "{text}");
        assert_eq!(
            serde_json::from_str::<WireMessage>(&text).expect("decode"),
            gif
        );
        let plain = serde_json::to_string(&message()).expect("encode");
        assert!(!plain.contains("video"), "{plain}");

        let request = AppLine::Request {
            id: 11,
            protocol: WireProtocol::Signal,
            command: WireCommand::DownloadVideo { file_id: 7 },
        };
        let encoded = encode(&request).expect("encode");
        assert_eq!(
            encoded.trim_end(),
            r#"{"type":"request","id":11,"protocol":"signal","command":{"name":"download_video","file_id":7}}"#
        );
        assert_eq!(
            decode::<AppLine>(encoded.trim_end()).expect("decode"),
            request
        );
        assert!(!WireCommand::DownloadVideo { file_id: 7 }.wakes_helper());
        assert!(!WireCommand::DownloadVideo { file_id: 7 }.reads_session_key());
        for event in [
            WireEvent::VideoReady {
                file_id: 7,
                path: PATH.into(),
            },
            WireEvent::VideoFailed { file_id: 7 },
        ] {
            let kind = event.kind();
            let line = HelperLine::Event {
                protocol: WireProtocol::WhatsApp,
                event,
            };
            let encoded = encode(&line).expect("encode");
            assert!(encoded.contains(kind), "{encoded}");
            assert_eq!(
                decode::<HelperLine>(encoded.trim_end()).expect("decode"),
                line
            );
            let shown = format!("{line:?}");
            assert!(
                !shown.contains("ana") && !shown.contains(".video"),
                "{shown}"
            );
        }
    }

    /// The lines of wire version 10. A document crosses as a handle with
    /// its name, its type, and its size. A message with no document has no
    /// key for it. The download request and both answers read back. `Debug`
    /// shows no name and no path.
    #[test]
    fn a_document_and_its_download_lines_survive_the_wire() {
        const PATH: &str = "/home/ana/files/7-notes.pdf";
        let mut with_file = message();
        with_file.file = Some(WireDocument {
            name: "notes.pdf".into(),
            mime: "application/pdf".into(),
            size: 2048,
            file_id: 7,
        });
        let text = serde_json::to_string(&with_file).expect("encode");
        assert!(
            text.contains(
                r#""file":{"name":"notes.pdf","mime":"application/pdf","size":2048,"file_id":7}"#
            ),
            "{text}"
        );
        assert_eq!(
            serde_json::from_str::<WireMessage>(&text).expect("decode"),
            with_file
        );
        assert!(!format!("{:?}", with_file.file).contains("notes"));
        let plain = serde_json::to_string(&message()).expect("encode");
        assert!(!plain.contains("\"file\""), "{plain}");

        let request = AppLine::Request {
            id: 11,
            protocol: WireProtocol::WhatsApp,
            command: WireCommand::DownloadDocument { file_id: 7 },
        };
        let encoded = encode(&request).expect("encode");
        assert_eq!(
            encoded.trim_end(),
            r#"{"type":"request","id":11,"protocol":"whatsapp","command":{"name":"download_document","file_id":7}}"#
        );
        assert_eq!(
            decode::<AppLine>(encoded.trim_end()).expect("decode"),
            request
        );
        assert!(!WireCommand::DownloadDocument { file_id: 7 }.wakes_helper());
        assert!(!WireCommand::DownloadDocument { file_id: 7 }.reads_session_key());
        for event in [
            WireEvent::FileReady {
                file_id: 7,
                path: PATH.into(),
            },
            WireEvent::FileFailed { file_id: 7 },
        ] {
            let kind = event.kind();
            let line = HelperLine::Event {
                protocol: WireProtocol::WhatsApp,
                event,
            };
            let encoded = encode(&line).expect("encode");
            assert!(encoded.contains(kind), "{encoded}");
            assert_eq!(
                decode::<HelperLine>(encoded.trim_end()).expect("decode"),
                line
            );
            let shown = format!("{line:?}");
            assert!(
                !shown.contains("ana") && !shown.contains("notes"),
                "{shown}"
            );
        }
    }

    /// A mention crosses with the message. A message with no mention has
    /// no key for it. `Debug` shows the range only.
    #[test]
    fn a_mention_crosses_with_the_message() {
        let mut with_mention = message();
        with_mention.body = "@Ana hi".into();
        with_mention.mentions = vec![WireMention {
            start: 0,
            end: 4,
            conversation_id: Some(CHAT.into()),
        }];
        let line = HelperLine::Event {
            protocol: WireProtocol::WhatsApp,
            event: WireEvent::MessageReceived {
                message: Box::new(with_mention),
            },
        };
        let text = serde_json::to_string(&line).expect("encode");
        assert!(text.contains("\"mentions\""), "{text}");
        let back: HelperLine = serde_json::from_str(&text).expect("decode");
        assert_eq!(back, line);
        let plain = serde_json::to_string(&message()).expect("encode");
        assert!(!plain.contains("mentions"), "{plain}");
        let debug = format!(
            "{:?}",
            WireMention {
                start: 0,
                end: 4,
                conversation_id: Some(CHAT.into()),
            }
        );
        assert_eq!(debug, "WireMention(0..4)");
        assert!(!debug.contains(PHONE));
    }

    /// Reactions and a reply cross with the message. A message with neither
    /// has no key for them, and a reactions event reads back.
    #[test]
    fn reactions_and_a_reply_cross_with_the_message() {
        let mut with_menu = message();
        with_menu.reactions = vec![WireReaction {
            emoji: "👍".into(),
            count: 2,
            mine: true,
            names: vec!["Ada".into()],
        }];
        with_menu.reply_to = Some("m0".into());
        let line = HelperLine::Event {
            protocol: WireProtocol::Signal,
            event: WireEvent::MessageReceived {
                message: Box::new(with_menu),
            },
        };
        let text = encode(&line).expect("encode");
        assert_eq!(decode::<HelperLine>(text.trim_end()).expect("decode"), line);
        let plain = encode(&HelperLine::Event {
            protocol: WireProtocol::Signal,
            event: WireEvent::MessageReceived {
                message: Box::new(message()),
            },
        })
        .expect("encode");
        assert!(!plain.contains("reactions") && !plain.contains("reply_to"));
        let reactions = HelperLine::Event {
            protocol: WireProtocol::WhatsApp,
            event: WireEvent::Reactions {
                conversation_id: CHAT.into(),
                message_id: "m1".into(),
                reactions: Vec::new(),
            },
        };
        let text = encode(&reactions).expect("encode");
        assert_eq!(
            decode::<HelperLine>(text.trim_end()).expect("decode"),
            reactions
        );
        assert_eq!(
            format!(
                "{:?}",
                WireReaction {
                    emoji: "👍".into(),
                    count: 2,
                    mine: true,
                    names: vec!["Ada".into()],
                }
            ),
            "WireReaction(2)",
            "Debug shows no emoji and no name"
        );
    }

    /// A photo crosses as one base64 string. A message with no photo has no
    /// `photo` key, and a line with no key still reads.
    #[test]
    fn a_photo_crosses_as_base64() {
        let mut with_photo = message();
        with_photo.photo = Some(WirePhoto {
            width: 512,
            height: 512,
            bytes: vec![0x52, 0x49, 0x46, 0x46],
        });
        let line = HelperLine::Event {
            protocol: WireProtocol::WhatsApp,
            event: WireEvent::MessageReceived {
                message: Box::new(with_photo.clone()),
            },
        };
        let text = encode(&line).expect("encode");
        assert!(text.contains("\"bytes\":\"UklGRg==\""), "{text}");
        assert_eq!(decode::<HelperLine>(text.trim_end()).expect("decode"), line);
        let plain = encode(&HelperLine::Event {
            protocol: WireProtocol::WhatsApp,
            event: WireEvent::MessageReceived {
                message: Box::new(message()),
            },
        })
        .expect("encode");
        assert!(!plain.contains("photo"), "{plain}");
        let debug = format!("{:?}", with_photo.photo);
        assert!(!debug.contains("82"), "{debug}");
    }

    #[test]
    fn call_lines_survive_the_wire_and_show_no_user_data() {
        let call = HelperLine::Event {
            protocol: WireProtocol::WhatsApp,
            event: WireEvent::Call {
                call: WireCall {
                    call: 3,
                    conversation_id: CHAT.into(),
                    title: "Ana".into(),
                    outbound: false,
                    video: true,
                    phase: WireCallPhase::Ringing,
                    muted: false,
                    camera: false,
                    peer_muted: false,
                    peer_camera: true,
                    video_asked: false,
                    rings: false,
                },
            },
        };
        let picture = HelperLine::CallMedia {
            call: 3,
            media: WireCallMedia::Video {
                data: vec![0, 0, 0, 1, 0x65, 0xff],
                timestamp: u32::MAX,
                keyframe: true,
                orientation: 3,
            },
        };
        for line in [call, picture] {
            let text = encode(&line).expect("encode");
            assert_eq!(decode::<HelperLine>(text.trim_end()).expect("decode"), line);
            let shown = format!("{line:?}");
            assert!(!shown.contains(CHAT) && !shown.contains("Ana"), "{shown}");
        }
        for media in [
            WireCallMedia::Audio {
                pcm: vec![1, 0, 255, 127],
            },
            WireCallMedia::KeyframeNeeded,
        ] {
            let line = AppLine::CallMedia { call: 3, media };
            let text = encode(&line).expect("encode");
            assert_eq!(decode::<AppLine>(text.trim_end()).expect("decode"), line);
        }
    }

    #[test]
    fn a_request_has_the_documented_json_shape() {
        let line = AppLine::Request {
            id: 7,
            protocol: WireProtocol::WhatsApp,
            command: WireCommand::OpenChat {
                conversation_id: CHAT.into(),
            },
        };
        assert_eq!(
            encode(&line).expect("encode"),
            format!(
                "{{\"type\":\"request\",\"id\":7,\"protocol\":\"whatsapp\",\"command\":{{\"name\":\"open_chat\",\"conversation_id\":\"{CHAT}\"}}}}\n"
            )
        );
        assert_eq!(
            encode(&AppLine::Shutdown).expect("encode"),
            "{\"type\":\"shutdown\"}\n"
        );
    }

    #[test]
    fn every_line_survives_a_round_trip() {
        let app = [
            AppLine::Request {
                id: u64::MAX,
                protocol: WireProtocol::WhatsApp,
                command: WireCommand::BeginLink {
                    generation: 3,
                    phone: Some(SecretText::new(PHONE)),
                },
            },
            AppLine::Request {
                id: 2,
                protocol: WireProtocol::Signal,
                command: WireCommand::ViewChat {
                    conversation_id: None,
                },
            },
            AppLine::Request {
                id: 3,
                protocol: WireProtocol::WhatsApp,
                command: WireCommand::SendText {
                    conversation_id: CHAT.into(),
                    body: BODY.into(),
                    request: 900_001,
                    reply_to: None,
                },
            },
            AppLine::Request {
                id: 4,
                protocol: WireProtocol::Signal,
                command: WireCommand::RetryStoreKey,
            },
            AppLine::Request {
                id: 5,
                protocol: WireProtocol::WhatsApp,
                command: WireCommand::SendText {
                    conversation_id: CHAT.into(),
                    body: BODY.into(),
                    request: 900_002,
                    reply_to: Some("m1".into()),
                },
            },
            AppLine::Request {
                id: 6,
                protocol: WireProtocol::Signal,
                command: WireCommand::DeleteMessage {
                    conversation_id: CHAT.into(),
                    message_id: "m1".into(),
                    for_everyone: true,
                },
            },
            AppLine::Request {
                id: 7,
                protocol: WireProtocol::WhatsApp,
                command: WireCommand::React {
                    conversation_id: CHAT.into(),
                    message_id: "m1".into(),
                    emoji: "👍".into(),
                    add: false,
                },
            },
            AppLine::Shutdown,
        ];
        for line in app {
            let text = encode(&line).expect("encode");
            assert_eq!(decode::<AppLine>(text.trim_end()).expect("decode"), line);
        }
        let helper = [
            HelperLine::Hello {
                protocol_version: PROTOCOL_VERSION,
                helper_version: "0.1.0".into(),
                protocols: vec![WireProtocol::WhatsApp],
            },
            HelperLine::Refused {
                reason: HelperRefusal::SessionInUse,
            },
            HelperLine::Refused {
                reason: HelperRefusal::NoClient,
            },
            HelperLine::Ack { id: 9 },
            HelperLine::Event {
                protocol: WireProtocol::WhatsApp,
                event: WireEvent::MessageReceived {
                    message: Box::new(message()),
                },
            },
            HelperLine::Event {
                protocol: WireProtocol::WhatsApp,
                event: WireEvent::Qr {
                    code: SecretText::new("qr-fixture"),
                    generation: 4,
                },
            },
            HelperLine::Event {
                protocol: WireProtocol::WhatsApp,
                event: WireEvent::ChatListLoaded,
            },
            HelperLine::Event {
                protocol: WireProtocol::Signal,
                event: WireEvent::StoreAccess {
                    reason: WireStoreAccess::KeychainDenied,
                },
            },
            HelperLine::Event {
                protocol: WireProtocol::WhatsApp,
                event: WireEvent::StoreAccess {
                    reason: WireStoreAccess::WrongKey,
                },
            },
            HelperLine::Stopped {
                protocol: WireProtocol::WhatsApp,
            },
        ];
        for line in helper {
            let text = encode(&line).expect("encode");
            assert_eq!(decode::<HelperLine>(text.trim_end()).expect("decode"), line);
        }
    }

    /// ADR 0012 section 4: a helper closes on a line with an unknown type,
    /// an unknown protocol, or an unknown field.
    #[test]
    fn an_unknown_type_protocol_or_field_does_not_decode() {
        for bad in [
            r#"{"type":"reboot"}"#,
            r#"{"type":"request","id":1,"protocol":"telegram","command":{"name":"connect"}}"#,
            r#"{"type":"request","id":1,"protocol":"whatsapp","command":{"name":"format_disk"}}"#,
            r#"{"type":"request","id":1,"protocol":"whatsapp","command":{"name":"connect"},"extra":1}"#,
            r#"{"type":"request","id":-1,"protocol":"whatsapp","command":{"name":"connect"}}"#,
            r#"["request"]"#,
            "not json",
            "",
        ] {
            assert!(decode::<AppLine>(bad).is_err(), "decoded: {bad}");
        }
    }

    /// Neither side logs a phone number, a chat id, or a message text
    /// (ADR 0012 "Secrets on the wire").
    #[test]
    fn debug_shows_no_user_data() {
        let lines = [
            format!(
                "{:?}",
                AppLine::Request {
                    id: 1,
                    protocol: WireProtocol::WhatsApp,
                    command: WireCommand::BeginLink {
                        generation: 1,
                        phone: Some(SecretText::new(PHONE)),
                    },
                }
            ),
            format!(
                "{:?}",
                AppLine::Request {
                    id: 2,
                    protocol: WireProtocol::WhatsApp,
                    command: WireCommand::SendText {
                        conversation_id: CHAT.into(),
                        body: BODY.into(),
                        request: 1,
                        reply_to: None,
                    },
                }
            ),
            format!(
                "{:?}",
                HelperLine::Event {
                    protocol: WireProtocol::WhatsApp,
                    event: WireEvent::MessageReceived {
                        message: Box::new(message()),
                    },
                }
            ),
            format!("{:?}", message()),
        ];
        for shown in lines {
            for secret in [PHONE, "15550199", BODY, "Ana"] {
                assert!(!shown.contains(secret), "{shown}");
            }
        }
    }

    #[test]
    fn a_history_cursor_without_runs_still_decodes() {
        let line = "{\"before_ms\":8,\"skipped\":1,\"resume\":false}\n";
        let cursor: WireHistoryCursor = decode(line.trim_end()).expect("decode");
        assert!(cursor.runs.is_empty());
        let with_run = WireHistoryCursor {
            before_ms: 8,
            skipped: 1,
            resume: false,
            runs: vec![WireHistorySkip {
                after_id: Some("8000:ada".into()),
                skipped: 1,
            }],
        };
        let encoded = encode(&with_run).expect("encode");
        assert_eq!(
            decode::<WireHistoryCursor>(encoded.trim_end()).expect("decode"),
            with_run
        );
    }

    #[test]
    fn the_session_key_is_read_only_for_an_account_command() {
        let begin = WireCommand::BeginLink {
            generation: 1,
            phone: None,
        };
        assert!(begin.reads_session_key());
        assert!(begin.wakes_helper());
        assert!(WireCommand::RetryStoreKey.reads_session_key());
        assert!(!WireCommand::RetryStoreKey.wakes_helper());
        for command in [
            WireCommand::Connect,
            WireCommand::Disconnect,
            WireCommand::Unlink,
            WireCommand::AcknowledgeGate,
            WireCommand::CancelLink,
            WireCommand::LoadChats,
        ] {
            assert!(!command.reads_session_key(), "{}", command.kind());
        }
        assert!(WireCommand::AcknowledgeGate.wakes_helper());
        assert!(!WireCommand::Connect.wakes_helper());
        // An unlink of a helper that does not run must not start a link.
        assert!(!WireCommand::Unlink.wakes_helper());
    }

    /// The unlink line of wire version 8: one name, no field, and no user
    /// data in `Debug`.
    #[test]
    fn an_unlink_request_survives_the_wire() {
        let line = AppLine::Request {
            id: 9,
            protocol: WireProtocol::WhatsApp,
            command: WireCommand::Unlink,
        };
        let encoded = encode(&line).expect("encode");
        assert_eq!(
            encoded.trim_end(),
            r#"{"type":"request","id":9,"protocol":"whatsapp","command":{"name":"unlink"}}"#
        );
        assert_eq!(decode::<AppLine>(encoded.trim_end()).expect("decode"), line);
        assert_eq!(format!("{:?}", WireCommand::Unlink), "WireCommand(unlink)");
    }
}
