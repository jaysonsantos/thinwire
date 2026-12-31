// SPDX-License-Identifier: AGPL-3.0-only
//! WhatsApp chat list and message store. No whatsapp-rust types and no UI calls.
//!
//! The live client (feature `whatsapp-web`) maps history-sync chunks and live
//! message batches into these records on the worker. Default builds test the
//! same rules with fakes.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;

use thinwire_protocol::{
    AdapterEvent, Arrival, ChatMessage, Conversation, Delivery, FOUND_MESSAGES_LIMIT, FoundMessage,
    ImageBytes, MessageAudio, MessageFile, MessagePhoto, MessageVideo, PhotoSize, ProtocolId,
    UserId, mention_links,
};

use super::pictures::{PictureChanges, PictureMark, Pictures, SavedPicture};

/// Prefix on every WhatsApp conversation id. The rest is the chat JID.
pub(super) const CONVERSATION_PREFIX: &str = "whatsapp:";

/// Messages kept per chat. Older ones drop off the front.
pub(super) const MESSAGES_PER_CHAT: usize = 200;
/// Rows of a chat after the user fetched an older page. It bounds the memory
/// and the rewrite of `inbox.sqlite` (#539).
pub(super) const FETCHED_MESSAGES_PER_CHAT: usize = 2000;

/// Handled ids kept per chat. Past this, the older half goes, oldest first
/// (#158 review).
const HANDLED_PER_CHAT: usize = 1_000;

/// Messages sent to the UI when a chat opens.
pub(super) const OPEN_CHAT_MESSAGES: usize = 50;

/// Chats sent to the UI on one chat-list load.
pub(super) const CHAT_PAGE: usize = 200;

const PREVIEW_CHARS: usize = 80;
const GROUP_SERVER: &str = "@g.us";
const PENDING_PREFIX: &str = "pending:";
const STATUS_BROADCAST: &str = "status@broadcast";
const BROADCAST_SERVER: &str = "@broadcast";
const NEWSLETTER_SERVER: &str = "@newsletter";

/// Downloaded sticker images kept in memory. Past this, the oldest goes.
/// A chat that opens again downloads a dropped image again.
const MEDIA_CACHE: usize = 200;

/// The largest sticker image the helper keeps. It must fit in one wire
/// line: it is `thinwire_ipc::WirePhoto::MAX_BYTES` (a test checks it).
pub(super) const MEDIA_MAX_BYTES: usize = 512 * 1024;

/// The body of a photo message with no caption.
pub(super) const PHOTO_LABEL: &str = "[photo]";
/// The body of a GIF with no caption.
pub(super) const GIF_LABEL: &str = "[GIF]";

/// The body of a document message with no caption and no file name.
pub(super) const DOCUMENT_LABEL: &str = "[document]";

/// The longest side of a sticker in the thread, in points. The image keeps
/// its own pixels, so it stays sharp on a high-density screen.
const STICKER_SIDE: u32 = 160;

/// The largest sticker file the helper downloads. A larger image than the
/// pipe takes is made smaller after the download.
#[cfg_attr(not(feature = "whatsapp-web"), allow(dead_code))]
pub(super) const STICKER_DOWNLOAD_MAX: u64 = 2 * 1024 * 1024;

/// The largest thumbnail of a video that the helper keeps. WhatsApp sends
/// a JPEG of some kilobytes.
#[cfg_attr(not(feature = "whatsapp-web"), allow(dead_code))]
pub(super) const THUMBNAIL_MAX_BYTES: usize = 64 * 1024;

/// How many times one image downloads in one run. A failed download asks
/// again when its chat opens again.
const MEDIA_TRIES: u8 = 3;

/// What a media file is. WhatsApp derives the file keys from it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum MediaClass {
    Sticker,
    Image,
    Audio,
    Video,
    Document,
}

/// The download reference of one media file: where the encrypted file is,
/// its key, and its hashes. The chat cache keeps it, so a row from before a
/// restart still downloads. `Debug` shows no key or path.
#[derive(Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub(super) struct MediaRef {
    pub class: MediaClass,
    pub direct_path: String,
    #[serde(with = "base64_bytes")]
    pub media_key: Vec<u8>,
    #[serde(with = "base64_bytes")]
    pub file_sha256: Vec<u8>,
    #[serde(with = "base64_bytes")]
    pub file_enc_sha256: Vec<u8>,
    /// Zero when the message does not say.
    pub file_length: u64,
    /// The MIME type from the message. Empty when the message does not
    /// say, and in a cache from before 2026-12-17. A forward sends it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub mime: String,
}

impl MediaRef {
    /// A reference that no server knows, for a test with a fake download.
    #[cfg(test)]
    pub(super) fn fake(class: MediaClass, name: &str) -> Self {
        Self {
            class,
            direct_path: format!("/fake/{name}"),
            media_key: vec![1; 32],
            file_sha256: vec![2; 32],
            file_enc_sha256: vec![3; 32],
            file_length: 3,
            mime: String::new(),
        }
    }
}

impl fmt::Debug for MediaRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "MediaRef({:?})", self.class)
    }
}

/// Bytes as one base64 string in the chat cache.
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

    /// The same for bytes that a message can lack.
    pub(super) mod option {
        use base64::Engine as _;

        use super::{Deserialize, Deserializer, STANDARD, Serializer};

        // serde gives the field by reference.
        pub(in super::super) fn serialize<S: Serializer>(
            bytes: &Option<Vec<u8>>,
            serializer: S,
        ) -> Result<S::Ok, S::Error> {
            match bytes {
                Some(bytes) => serializer.serialize_some(&STANDARD.encode(bytes)),
                None => serializer.serialize_none(),
            }
        }

        pub(in super::super) fn deserialize<'de, D: Deserializer<'de>>(
            deserializer: D,
        ) -> Result<Option<Vec<u8>>, D::Error> {
            Option::<String>::deserialize(deserializer)?
                .map(|text| STANDARD.decode(text).map_err(serde::de::Error::custom))
                .transpose()
        }
    }
}

/// The message that a reply answers, as the reply carries it: the JID of
/// its sender and its text. The app shows it when that message is not in
/// the open thread, for example a message older than the cache.
#[derive(Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub(super) struct Quote {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender_jid: Option<String>,
    pub text: String,
}

impl std::fmt::Debug for Quote {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Quote(<redacted>)")
    }
}

/// A sticker on a message. The image downloads after the row shows. Until
/// then, and when the download fails, the row shows "[sticker]".
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub(super) struct Sticker {
    /// Pixel size from the message. Zero when the message has none.
    pub width: u32,
    pub height: u32,
    pub media: MediaRef,
    /// A photo message, not a sticker. Its download is made smaller to fit
    /// the pipe, and it shows at its own size, with its caption.
    pub photo: bool,
}

impl Sticker {
    fn photo(&self, bytes: &ImageBytes) -> MessagePhoto {
        // A photo shows at the size of its image. The bytes are a JPEG, PNG,
        // or WebP that fits the pipe, so only the header is read.
        if self.photo
            && let Some(photo) = thinwire_protocol::photo_resize::photo_from_bytes(bytes.as_slice())
        {
            return photo;
        }
        let (width, height) = sticker_side(self.width, self.height);
        MessagePhoto {
            width,
            height,
            mini: None,
            sizes: vec![PhotoSize {
                width,
                height,
                file_id: None,
                path: None,
                bytes: Some(bytes.clone()),
            }],
            has_spoiler: false,
            is_secret: false,
            failed: false,
        }
    }
}

/// A voice note or an audio file on a message. It downloads when the user
/// presses Play.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub(super) struct Voice {
    /// Zero when the message does not say.
    pub seconds: u32,
    pub media: MediaRef,
}

/// A video on a message. It downloads when the user presses Play. The
/// message has the first picture of the clip as a small JPEG.
#[derive(Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub(super) struct Video {
    /// Zero when the message does not say.
    pub seconds: u32,
    /// Pixel size from the message. Zero when the message has none.
    pub width: u32,
    pub height: u32,
    pub media: MediaRef,
    /// A video message: a round clip that a person records in the chat.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub note: bool,
    /// A GIF: a clip with no sound that plays again and again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub gif: bool,
    /// The JPEG thumbnail of the message.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "base64_bytes::option"
    )]
    pub thumbnail: Option<Vec<u8>>,
}

// The thumbnail is a picture of the user: `Debug` shows only its size.
impl fmt::Debug for Video {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Video")
            .field("seconds", &self.seconds)
            .field("size", &(self.width, self.height))
            .field("note", &self.note)
            .field("gif", &self.gif)
            .field("thumbnail", &self.thumbnail.as_ref().map(Vec::len))
            .finish_non_exhaustive()
    }
}

impl Video {
    /// The thumbnail as the photo of the row. It shows at the size of the
    /// video. `None` when the message has no thumbnail that is an image.
    fn photo(&self) -> Option<MessagePhoto> {
        let bytes = self.thumbnail.as_ref()?;
        let (width, height) = thinwire_protocol::photo_resize::image_size(bytes)?;
        let (width, height) = if self.width > 0 && self.height > 0 {
            (self.width, self.height)
        } else {
            (width, height)
        };
        Some(thinwire_protocol::photo_resize::photo(
            width,
            height,
            bytes.clone(),
        ))
    }

    fn clip(&self, file_id: i32) -> Option<MessageVideo> {
        let clip = MessageVideo::new(self.seconds, self.width, self.height, file_id, None)?;
        Some(match (self.note, self.gif) {
            (true, _) => clip.into_note(),
            (false, true) => clip.into_gif(),
            (false, false) => clip,
        })
    }
}

/// A document on a message. It downloads when the user asks. `Debug` shows
/// no name.
#[derive(Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub(super) struct Document {
    /// The file name from the message. It can be empty.
    pub name: String,
    pub mime: String,
    /// Bytes. Zero when the message does not say.
    pub size: u64,
    /// `None` for a file that the helper does not download: it is too
    /// large, or the message has no complete reference.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media: Option<MediaRef>,
}

impl fmt::Debug for Document {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Document")
            .field("size", &self.size)
            .field("media", &self.media)
            .finish_non_exhaustive()
    }
}

impl Document {
    /// The body of a document row with no caption: the file name, or
    /// [`DOCUMENT_LABEL`] for a document with no name.
    pub(super) fn label(&self) -> &str {
        let name = self.name.trim();
        if name.is_empty() {
            DOCUMENT_LABEL
        } else {
            name
        }
    }

    /// A `.gif` file: it plays in its row, over the line of the file.
    fn is_gif(&self) -> bool {
        self.media.is_some() && thinwire_protocol::is_gif_mime(&self.mime)
    }

    fn file(&self, file_id: i32) -> MessageFile {
        MessageFile::new(
            self.name.clone(),
            self.mime.clone(),
            self.size,
            if self.media.is_some() { file_id } else { 0 },
            None,
            None,
        )
    }
}

/// The handle of the audio of one message for `DownloadVoice`, of its
/// video for `DownloadVideo`, and of its document for `DownloadDocument`. The same message has the same handle in every
/// run, so a row from before a helper restart still downloads. Always
/// positive.
pub(super) fn voice_file_id(jid: &str, id: &str) -> i32 {
    let low = u32::try_from(hash_of(&(jid, id)) & 0x7fff_ffff).unwrap_or(1);
    i32::try_from(low).unwrap_or(1).max(1)
}

/// The display size of a sticker: the longest side is [`STICKER_SIDE`]. A
/// sticker with no size is a square.
fn sticker_side(width: u32, height: u32) -> (u32, u32) {
    if width == 0 || height == 0 {
        return (STICKER_SIDE, STICKER_SIDE);
    }
    let long = width.max(height);
    let scale = |side: u32| {
        u32::try_from(u64::from(side) * u64::from(STICKER_SIDE) / u64::from(long))
            .unwrap_or(STICKER_SIDE)
            .max(1)
    };
    (scale(width), scale(height))
}

/// One media download the session must start. `Debug` shows no JID.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct MediaRequest {
    pub chat_jid: String,
    pub id: String,
    pub media: MediaRef,
}

impl fmt::Debug for MediaRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("MediaRequest(<redacted>)")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum MediaState {
    /// The download runs. The number is the count of downloads so far.
    Requested(u8),
    Ready(ImageBytes),
    /// The number is the count of downloads that failed.
    Failed(u8),
}

/// What the inbox knows about one person.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct KnownUser {
    /// The id on the messages of that person: the LID when it is known.
    pub id: String,
    /// The name to show: never the raw JID.
    pub name: String,
    /// The other JID of that person: a picture can be there only.
    pub other: Option<String>,
    /// Not in the address book, with a name of their own choice.
    pub unsaved: bool,
    /// The phone number, ready to show.
    pub phone: Option<String>,
}

/// One text-like message from history sync or live traffic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct WaMessage {
    pub chat_jid: String,
    pub id: String,
    pub from_me: bool,
    /// Sender push name, when the server sent one.
    pub sender_name: Option<String>,
    /// Sender JID. In a DM this is the chat JID. Used when no name is known.
    pub sender_jid: Option<String>,
    /// The other JID of the sender: the phone JID of a LID, or the LID of a
    /// phone JID. Only a live message has it. It is not saved with the row:
    /// the inbox keeps the pair in its saved phone map.
    pub sender_alt: Option<String>,
    /// Plain text. Media becomes a short label.
    pub body: String,
    /// Unix seconds.
    pub timestamp: i64,
    /// The sticker of a sticker message. `body` is then "[sticker]".
    pub sticker: Option<Sticker>,
    /// The audio of a voice note or an audio message.
    pub voice: Option<Voice>,
    /// The video of a video message, of a round video message, or of a GIF.
    pub video: Option<Video>,
    /// The file of a document message.
    pub document: Option<Document>,
    /// The id of the message that this one replies to.
    pub reply_to: Option<String>,
    /// The sender and the text of that message, from the reply.
    pub quote: Option<Quote>,
    /// The reactions: who reacted ([`ME`] or a JID) and the emoji. Sorted by
    /// who, one entry for each person.
    pub reactions: Vec<(String, String)>,
    /// The JIDs that the body mentions, from the context info. The body
    /// has "@" and the user part of each JID.
    pub mentions: Vec<String>,
    /// The preview card of a web link in the body, as the sender made it.
    pub link: Option<Link>,
    /// The message has media that the cache keeps no reference for: a
    /// view-once file, or a file larger than the helper keeps. The body is
    /// then only its caption or its label, so the row does not forward.
    pub lost_media: bool,
    /// The message mentions this account, or replies to a message of it.
    /// It is not saved: only a live message notifies.
    pub mentions_me: bool,
}

impl WaMessage {
    /// The JID of the sender. In a one-to-one chat this is the chat.
    fn sender(&self) -> &str {
        self.sender_jid.as_deref().unwrap_or(&self.chat_jid)
    }
}

/// The preview card of a web link that the sender of a text made: the
/// address, the title, the text, and a small JPEG. `Debug` shows no
/// address and no text.
#[derive(Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub(super) struct Link {
    pub url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// The JPEG thumbnail of the message, at most [`LINK_THUMBNAIL_BYTES`].
    #[serde(default, skip_serializing_if = "Vec::is_empty", with = "base64_bytes")]
    pub thumbnail: Vec<u8>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub video: bool,
}

/// The largest thumbnail of a link card that the helper keeps. It crosses
/// the pipe beside the message, and the chat cache keeps it.
#[cfg_attr(not(feature = "whatsapp-web"), allow(dead_code))]
pub(super) const LINK_THUMBNAIL_BYTES: usize = 96 * 1024;

impl fmt::Debug for Link {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Link(thumbnail: {} bytes, video: {})",
            self.thumbnail.len(),
            self.video
        )
    }
}

impl Link {
    /// The card of the app. The thumbnail shows at its own pixel size.
    fn preview(&self) -> thinwire_protocol::LinkPreview {
        let photo = (!self.thumbnail.is_empty())
            .then(|| thinwire_protocol::photo_resize::photo_from_bytes(&self.thumbnail))
            .flatten();
        thinwire_protocol::LinkPreview {
            url: self.url.clone(),
            site_name: String::new(),
            title: self.title.clone(),
            description: self.description.clone(),
            photo,
            is_video: self.video,
        }
        .trimmed()
    }
}

/// Who reacted, for a reaction of this account.
pub(super) const ME: &str = "me";

/// One address-book contact from the phone (app-state `ContactAction`).
/// `name` is `None` when the phone removed the contact or has no name.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct WaContact {
    pub jid: String,
    pub name: Option<String>,
    pub lid: Option<String>,
    pub phone: Option<String>,
}

// The fields are user data: Debug shows none of them.
impl std::fmt::Debug for WaContact {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WaContact")
            .field("has_name", &self.name.is_some())
            .finish_non_exhaustive()
    }
}

/// One reaction from a live message. An empty `emoji` removes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct WaReaction {
    pub chat_jid: String,
    pub target_id: String,
    /// [`ME`] for this account, else the sender JID.
    pub reactor: String,
    pub emoji: String,
}

/// The key and the text of one cached message, for a reply, a reaction, or
/// a delete.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TargetRef {
    pub id: String,
    pub from_me: bool,
    pub sender_jid: Option<String>,
    pub body: String,
    pub timestamp: i64,
}

/// Set the reaction of `reactor`. An empty `emoji` removes it.
pub(super) fn set_reaction(reactions: &mut Vec<(String, String)>, reactor: &str, emoji: &str) {
    reactions.retain(|(who, _)| who != reactor);
    if !emoji.is_empty() {
        reactions.push((reactor.to_owned(), emoji.to_owned()));
        reactions.sort();
    }
}

/// The counts of each emoji, in the order of the first person who chose it.
/// `name` gives the name of each other person.
pub(super) fn reaction_counts(
    reactions: &[(String, String)],
    name: impl Fn(&str) -> String,
) -> Vec<thinwire_protocol::Reaction> {
    let mut counts: Vec<thinwire_protocol::Reaction> = Vec::new();
    for (who, emoji) in reactions {
        let index = match counts.iter().position(|reaction| &reaction.emoji == emoji) {
            Some(index) => {
                counts[index].count = counts[index].count.saturating_add(1);
                index
            }
            None => {
                counts.push(thinwire_protocol::Reaction {
                    emoji: emoji.clone(),
                    count: 1,
                    mine: false,
                    names: Vec::new(),
                });
                counts.len() - 1
            }
        };
        let reaction = &mut counts[index];
        if who == ME {
            reaction.mine = true;
        } else {
            reaction.names.push(name(who));
        }
    }
    counts
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct HistoryAnchor {
    pub id: String,
    pub from_me: bool,
    pub timestamp: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct OlderDecision {
    pub events: Vec<AdapterEvent>,
    pub more_cached: bool,
    pub anchor: Option<HistoryAnchor>,
    pub ended: bool,
}

impl OlderDecision {
    pub(super) fn closed() -> Self {
        Self {
            events: Vec::new(),
            more_cached: false,
            anchor: None,
            ended: true,
        }
    }
}

/// One conversation from a history-sync chunk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct HistoryChat {
    pub jid: String,
    pub name: Option<String>,
    pub unread: u32,
    /// Unix seconds of the last activity.
    pub timestamp: i64,
    pub messages: Vec<WaMessage>,
    /// The phone's mute setting for this chat, from the history sync.
    pub mute: Mute,
}

/// A WhatsApp chat mute, as the phone set it (#32). A muted chat does not
/// notify.
#[cfg_attr(not(any(test, feature = "whatsapp-web")), allow(dead_code))]
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, Default, serde::Serialize, serde::Deserialize,
)]
pub(super) enum Mute {
    #[default]
    Off,
    Forever,
    /// Muted until this Unix time in milliseconds.
    UntilMs(i64),
}

/// A positive mute end below this is in seconds, not milliseconds. The
/// history sync field names no unit; 10^11 s is the year 5138.
#[cfg_attr(not(any(test, feature = "whatsapp-web")), allow(dead_code))]
const SECONDS_BELOW: i64 = 100_000_000_000;

#[cfg_attr(not(any(test, feature = "whatsapp-web")), allow(dead_code))]
fn end_ms(end: i64) -> i64 {
    if end < SECONDS_BELOW {
        end.saturating_mul(1000)
    } else {
        end
    }
}

impl Mute {
    /// From an app-state `MuteAction`: `mute_end_timestamp` is -1 for no
    /// end, 0 for unmuted, and a positive end time.
    #[cfg_attr(not(any(test, feature = "whatsapp-web")), allow(dead_code))]
    pub(super) fn from_action(muted: Option<bool>, end: Option<i64>) -> Self {
        match (muted, end) {
            (Some(false), _) | (None | Some(true), Some(0)) | (None, None) => Self::Off,
            (Some(true), None) => Self::Forever,
            (_, Some(end)) if end < 0 => Self::Forever,
            (_, Some(end)) => Self::UntilMs(end_ms(end)),
        }
    }

    /// From the history sync `Conversation.mute_end_time`: none or 0 is not
    /// muted; a value past `i64::MAX` has no end.
    #[cfg_attr(not(any(test, feature = "whatsapp-web")), allow(dead_code))]
    pub(super) fn from_history(end: Option<u64>) -> Self {
        match end {
            None | Some(0) => Self::Off,
            Some(end) => i64::try_from(end).map_or(Self::Forever, |end| Self::UntilMs(end_ms(end))),
        }
    }

    pub(super) const fn is_on(self, now_ms: i64) -> bool {
        match self {
            Self::Off => false,
            Self::Forever => true,
            Self::UntilMs(end) => end > now_ms,
        }
    }
}

pub(super) fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        })
}

#[derive(Debug, Clone, Default)]
struct ChatRecord {
    name: Option<String>,
    unread: u32,
    timestamp: i64,
    /// Sorted by `(timestamp, id)`.
    messages: Vec<WaMessage>,
    /// Local `pending:` ids whose send failed. The user can resend them.
    failed: HashSet<String>,
    /// Local ids of photo and video sends. Their files are not kept, so a
    /// failed one cannot be sent again.
    media_sends: HashSet<String>,
    /// The user saw this chat up to this message time (Unix seconds). A later
    /// history chunk carries the phone's older unread count, so a chat read
    /// here changes its count only by new messages (#98). A message older
    /// than this time does not count. It only moves forward (#158 review).
    read_at: Option<i64>,
    /// Inbound ids handled since the read point, with their time and arrival
    /// number: counted, or seen in the read second. A repeat does not count
    /// again, also after its row left the capped cache (Codex r4131089163,
    /// r4131622220). An id older than the read point goes: the read point
    /// refuses it already (Codex r4132341446, #158 review). At most
    /// [`HANDLED_PER_CHAT`] ids.
    handled: HashMap<String, (i64, u64)>,
    /// Arrival number of the newest id in `handled`.
    handled_seq: u64,
    /// Server ids that still carry the local send clock. `confirm_send`
    /// keeps that clock until a server or live copy arrives. The read point
    /// skips them (Codex r4132341439).
    optimistic: HashSet<String>,
    /// Newest activity time from history sync. A dropped send falls back to
    /// it (Codex r4131089177).
    history_at: i64,
    history_ended: bool,
    keeps_older: bool,
    mute: Mute,
    /// A live `MuteUpdate` of this connection set `mute`: an older history
    /// chunk does not change it again. A reconnect clears it (#168 item 12).
    mute_live: bool,
}

impl ChatRecord {
    /// Take everything of `old`, the chat of the same account under its
    /// other JID. `key` is the JID of this chat. Returns the ids of the
    /// messages that this chat did not have.
    fn absorb(&mut self, old: Self, key: &str) -> HashSet<String> {
        let empty = self.messages.is_empty();
        self.history_ended = old.history_ended && (empty || self.history_ended);
        self.name = self.name.take().or(old.name);
        self.unread = self.unread.saturating_add(old.unread);
        self.timestamp = self.timestamp.max(old.timestamp);
        self.history_at = self.history_at.max(old.history_at);
        self.read_at = self.read_at.max(old.read_at);
        if !self.mute_live && (old.mute_live || self.mute == Mute::Off) {
            self.mute = old.mute;
        }
        self.mute_live |= old.mute_live;
        self.keeps_older |= old.keeps_older;
        self.failed.extend(old.failed);
        self.media_sends.extend(old.media_sends);
        self.optimistic.extend(old.optimistic);
        for (id, (timestamp, _)) in old.handled {
            self.remember(&id, timestamp);
        }
        let known: HashSet<String> = self.messages.iter().map(|row| row.id.clone()).collect();
        let mut moved = HashSet::new();
        for mut message in old.messages {
            if known.contains(&message.id) {
                continue;
            }
            message.chat_jid = key.to_owned();
            moved.insert(message.id.clone());
            self.messages.push(message);
        }
        if sort_and_trim(&mut self.messages, self.keeps_older) {
            self.history_ended = false;
        }
        moved
    }

    /// The user sees every message of this chat now.
    fn mark_read(&mut self) {
        self.unread = 0;
        let read_at = self.count_from(self.server_time());
        // Rows of the read second were seen; a later copy must not count. A
        // new id in that second still counts. An older id needs no entry:
        // the read point refuses it (Codex r4132341446, #158 review).
        let seen: Vec<(String, i64)> = self
            .messages
            .iter()
            .filter(|row| !row.from_me && row.timestamp >= read_at)
            .map(|row| (row.id.clone(), row.timestamp))
            .collect();
        for (id, timestamp) in seen {
            self.remember(&id, timestamp);
        }
    }

    /// Another device of this account read this chat up to `at` (Unix
    /// seconds): a read there, or an own message from there. An inbound
    /// message after `at` stays unread. A time that is not after the read
    /// point changes nothing.
    fn read_up_to(&mut self, at: i64) {
        if self.read_at.is_some_and(|old| old >= at) {
            return;
        }
        let point = self.count_from(at);
        // The rows of the read second were seen, and the rows after it are
        // counted: a later copy of one of them must not count again.
        let rows: Vec<(String, i64)> = self
            .messages
            .iter()
            .filter(|row| !row.from_me && row.timestamp >= point)
            .map(|row| (row.id.clone(), row.timestamp))
            .collect();
        let newer = rows.iter().filter(|(_, time)| *time > point).count();
        for (id, timestamp) in rows {
            self.remember(&id, timestamp);
        }
        self.unread = self.unread.min(u32::try_from(newer).unwrap_or(u32::MAX));
    }

    /// Move the read point forward to `point` and drop the handled ids older
    /// than it. Returns the read point. It never moves back.
    fn count_from(&mut self, point: i64) -> i64 {
        let point = self.read_at.map_or(point, |old| old.max(point));
        self.read_at = Some(point);
        self.handled.retain(|_, (timestamp, _)| *timestamp >= point);
        point
    }

    /// Note one inbound id as handled. `false` if it was handled before.
    fn remember(&mut self, id: &str, timestamp: i64) -> bool {
        if self.handled.contains_key(id) {
            return false;
        }
        self.handled_seq += 1;
        self.handled
            .insert(id.to_string(), (timestamp, self.handled_seq));
        if self.handled.len() > HANDLED_PER_CHAT {
            self.forget_older_half();
        }
        true
    }

    /// Keep the newer half of `handled`, by time and then by arrival, so a
    /// chat with equal times keeps a bound too (#158 review). The read point
    /// stays: a late new message older than the ids kept still counts. A
    /// repeat of a dropped id can count again. That needs more than
    /// [`HANDLED_PER_CHAT`] ids since the read (#168 item 5).
    fn forget_older_half(&mut self) {
        let mut order: Vec<(i64, u64)> = self.handled.values().copied().collect();
        order.sort_unstable();
        let keep = order[order.len() / 2];
        self.handled.retain(|_, entry| *entry >= keep);
    }

    /// The newest server time of this chat: the newest row that is not a
    /// local `pending:` send and not a confirmed send still on the local
    /// clock. A local send time can be ahead of the server's clock, and a
    /// later inbound message with an earlier server time must still count
    /// (#158 review, Codex r4132341439). The history time counts only with
    /// no such row: it can be newer than the rows of a chunk, and the user
    /// did not see a message between them (#168 item 6).
    fn server_time(&self) -> i64 {
        self.messages
            .iter()
            .filter(|row| !row.id.starts_with(PENDING_PREFIX) && !self.optimistic.contains(&row.id))
            .map(|row| row.timestamp)
            .max()
            .unwrap_or(self.history_at)
    }

    /// Count one new inbound message of a chat read here, from history or
    /// live. `true` if it adds to unread: not stored, not handled since the
    /// read, and not older than the read point. Both paths use this one rule
    /// (#158 review), so `handled` keeps no id older than the read point.
    fn counts_after_read(&mut self, message: &WaMessage) -> bool {
        let Some(read_at) = self.read_at else {
            return false;
        };
        if message.from_me || message.timestamp < read_at {
            return false;
        }
        let stored = self.messages.iter().any(|row| row.id == message.id);
        !stored && self.remember(&message.id, message.timestamp)
    }

    /// The chat time from what is still here: the newest row, or the
    /// history time.
    fn restore_time(&mut self) {
        let newest = self.messages.iter().map(|row| row.timestamp).max();
        self.timestamp = newest.unwrap_or(0).max(self.history_at);
    }
}

// region: disk cache

/// One saved message. A pending or failed send is not saved.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub(super) struct SavedMessage {
    pub id: String,
    pub from_me: bool,
    pub sender_name: Option<String>,
    pub sender_jid: Option<String>,
    pub body: String,
    pub timestamp: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quote: Option<Quote>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reactions: Vec<(String, String)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mentions: Vec<String>,
    /// The card of a web link in the body.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<Link>,
    /// See [`WaMessage::lost_media`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub lost_media: bool,
    /// The download references of the media. A row from before a restart
    /// thus shows its sticker or its photo again, and plays its audio or
    /// its video.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sticker: Option<Sticker>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voice: Option<Voice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video: Option<Video>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub document: Option<Document>,
}

/// One saved chat: the row and its messages.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub(super) struct SavedChat {
    pub name: Option<String>,
    pub unread: u32,
    pub timestamp: i64,
    pub read_at: Option<i64>,
    pub history_at: i64,
    pub mute: Mute,
    pub messages: Vec<SavedMessage>,
}

/// The chat list that a saved session loads at its start.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct SavedInbox {
    pub chats: Vec<(String, SavedChat)>,
    pub names: Vec<(String, String)>,
    /// Address-book names by JID.
    pub contacts: Vec<(String, String)>,
    /// The phone JID of each LID.
    pub phones: Vec<(String, String)>,
    /// The small profile pictures by JID.
    pub pictures: Vec<(String, SavedPicture)>,
}

/// A full table of JID pairs and the hash of its rows.
pub(super) type PairTable = Option<(u64, Vec<(String, String)>)>;

/// What changed since the last save: chats to write, chats to remove, and
/// the push names, the address-book names, and the phone JIDs when they
/// changed, and the pictures that changed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct InboxChanges {
    pub chats: Vec<(String, u64, SavedChat)>,
    pub removed: Vec<String>,
    pub names: PairTable,
    pub contacts: PairTable,
    pub phones: PairTable,
    pub pictures: PictureChanges,
}

impl InboxChanges {
    pub(super) fn is_empty(&self) -> bool {
        self.chats.is_empty()
            && self.removed.is_empty()
            && self.names.is_none()
            && self.contacts.is_none()
            && self.phones.is_none()
            && self.pictures.is_empty()
    }
}

/// Hashes of the chats and the name tables that the disk holds now.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct SavedHashes {
    chats: HashMap<String, u64>,
    names: u64,
    contacts: u64,
    phones: u64,
    pictures: HashMap<String, PictureMark>,
}

impl SavedHashes {
    /// The disk took these changes.
    pub(super) fn apply(&mut self, changes: &InboxChanges) {
        for (jid, hash, _) in &changes.chats {
            self.chats.insert(jid.clone(), *hash);
        }
        for jid in &changes.removed {
            self.chats.remove(jid);
        }
        if let Some((hash, _)) = &changes.names {
            self.names = *hash;
        }
        if let Some((hash, _)) = &changes.contacts {
            self.contacts = *hash;
        }
        if let Some((hash, _)) = &changes.phones {
            self.phones = *hash;
        }
        changes.pictures.apply(&mut self.pictures);
    }
}

/// The rows of `map`, sorted, and their hash.
fn sorted_pairs(map: &HashMap<String, String>) -> (u64, Vec<(String, String)>) {
    let mut rows: Vec<(String, String)> = map
        .iter()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    rows.sort();
    (hash_of(&rows), rows)
}

/// The rows of `map` when their hash is not `saved`.
fn changed_pairs(map: &HashMap<String, String>, saved: u64) -> PairTable {
    let (hash, rows) = sorted_pairs(map);
    (hash != saved).then_some((hash, rows))
}

/// Writes the chat cache. The live client keeps it in an encrypted file
/// beside the device store. Tests use a fake.
pub(super) trait InboxStore: Send + Sync {
    /// Write the changes in one transaction.
    fn save(&self, changes: &InboxChanges) -> Result<(), ()>;
}

fn saved_message(message: &WaMessage) -> SavedMessage {
    SavedMessage {
        id: message.id.clone(),
        from_me: message.from_me,
        sender_name: message.sender_name.clone(),
        sender_jid: message.sender_jid.clone(),
        body: message.body.clone(),
        timestamp: message.timestamp,
        reply_to: message.reply_to.clone(),
        quote: message.quote.clone(),
        reactions: message.reactions.clone(),
        mentions: message.mentions.clone(),
        sticker: message.sticker.clone(),
        voice: message.voice.clone(),
        video: message.video.clone(),
        document: message.document.clone(),
        link: message.link.clone(),
        lost_media: message.lost_media,
    }
}

fn hash_of(value: &impl std::hash::Hash) -> u64 {
    use std::hash::{BuildHasher, BuildHasherDefault, DefaultHasher};
    BuildHasherDefault::<DefaultHasher>::default().hash_one(value)
}

impl ChatRecord {
    fn saved(&self) -> SavedChat {
        SavedChat {
            name: self.name.clone(),
            unread: self.unread,
            timestamp: self.timestamp,
            read_at: self.read_at,
            history_at: self.history_at,
            mute: self.mute,
            messages: self
                .messages
                .iter()
                .filter(|row| !row.id.starts_with(PENDING_PREFIX))
                .map(saved_message)
                .collect(),
        }
    }
}

// endregion: disk cache

/// In-memory WhatsApp inbox for one linked device.
#[derive(Debug, Default)]
pub(super) struct Inbox {
    chats: HashMap<String, ChatRecord>,
    /// Push names from history sync and from messages, keyed by JID.
    names: HashMap<String, String>,
    /// Address-book names from the phone (app-state `ContactAction`), keyed
    /// by JID. A contact with a LID and a phone JID has both keys.
    contacts: HashMap<String, String>,
    open: Option<String>,
    next_pending: u64,
    /// Chats sent by the chat-list pages so far (newest first).
    listed: usize,
    /// Sticker images by chat JID and message id.
    media: HashMap<(String, String), MediaState>,
    /// Ready images, oldest first, for the [`MEDIA_CACHE`] limit.
    media_ready: VecDeque<(String, String)>,
    /// The phone JID of each LID that the inbox knows: from the device
    /// store, from a live message, or from an address-book contact. Saved,
    /// so a name that the inbox has under one JID names the other JID too
    /// after a restart.
    phones: HashMap<String, String>,
    /// The LID of each phone JID in `phones`. Built from `phones`, not saved.
    lids: HashMap<String, String>,
    /// The JIDs already asked for their other JID.
    phone_asks: HashSet<String>,
    /// The small pictures of chats and group senders. Saved.
    pictures: Pictures,
}

impl Inbox {
    /// The chats and the names that changed since `saved`. A chat with no
    /// row any more is in `removed`.
    pub(super) fn changes(&self, saved: &SavedHashes) -> InboxChanges {
        let mut changes = InboxChanges::default();
        for (jid, record) in &self.chats {
            let chat = record.saved();
            let hash = hash_of(&chat);
            if saved.chats.get(jid) != Some(&hash) {
                changes.chats.push((jid.clone(), hash, chat));
            }
        }
        changes.removed = saved
            .chats
            .keys()
            .filter(|jid| !self.chats.contains_key(*jid))
            .cloned()
            .collect();
        changes.names = changed_pairs(&self.names, saved.names);
        changes.contacts = changed_pairs(&self.contacts, saved.contacts);
        changes.phones = changed_pairs(&self.phones, saved.phones);
        changes.pictures = self.pictures.changes(&saved.pictures);
        changes
    }

    /// Load the saved chat list of this device. A chat the inbox already
    /// has stays as it is. Returns the hashes of what the disk holds.
    pub(super) fn restore(&mut self, saved: SavedInbox) -> SavedHashes {
        let mut hashes = SavedHashes::default();
        for (jid, name) in saved.names {
            self.names.entry(jid).or_insert(name);
        }
        for (jid, name) in saved.contacts {
            self.contacts.entry(jid).or_insert(name);
        }
        for (lid, phone) in saved.phones {
            if !self.phones.contains_key(&lid) {
                self.learn_pair(&lid, &phone);
            }
        }
        hashes.names = sorted_pairs(&self.names).0;
        hashes.contacts = sorted_pairs(&self.contacts).0;
        hashes.phones = sorted_pairs(&self.phones).0;
        hashes.pictures = self.pictures.restore(saved.pictures);
        for (jid, chat) in saved.chats {
            if !is_inbox_chat(&jid) || self.chats.contains_key(&jid) {
                continue;
            }
            hashes.chats.insert(jid.clone(), hash_of(&chat));
            let record = ChatRecord {
                name: chat.name,
                unread: chat.unread,
                timestamp: chat.timestamp,
                read_at: chat.read_at,
                history_at: chat.history_at,
                mute: chat.mute,
                messages: chat
                    .messages
                    .into_iter()
                    .map(|message| WaMessage {
                        lost_media: message.lost_media,
                        chat_jid: jid.clone(),
                        id: message.id,
                        from_me: message.from_me,
                        sender_name: message.sender_name,
                        sender_jid: message.sender_jid,
                        sender_alt: None,
                        body: message.body,
                        timestamp: message.timestamp,
                        sticker: message.sticker,
                        voice: message.voice,
                        video: message.video,
                        document: message.document,
                        reply_to: message.reply_to,
                        quote: message.quote,
                        reactions: message.reactions,
                        mentions: message.mentions,
                        link: message.link,
                        mentions_me: false,
                    })
                    .collect(),
                ..ChatRecord::default()
            };
            self.chats.insert(jid, record);
        }
        // A cache from before one chat for each account can have two.
        let pairs: Vec<(String, String)> = self
            .phones
            .iter()
            .map(|(lid, phone)| (lid.clone(), phone.clone()))
            .collect();
        for (lid, phone) in pairs {
            let _ = self.join_chats(&lid, &phone);
        }
        hashes
    }

    pub(super) fn clear(&mut self) -> Vec<AdapterEvent> {
        let removed = self
            .chats
            .keys()
            .map(|jid| AdapterEvent::ConversationRemoved {
                protocol: ProtocolId::WhatsApp,
                id: conversation_id(jid),
            })
            .collect();
        *self = Self::default();
        removed
    }

    /// The newest chats of the inbox, newest first, at most `limit`.
    pub(super) fn recent_chats(&self, limit: usize) -> Vec<String> {
        let mut chats: Vec<(&String, i64)> = self
            .chats
            .iter()
            .filter(|(jid, _)| is_inbox_chat(jid))
            .map(|(jid, record)| (jid, record.timestamp))
            .collect();
        chats.sort_by_key(|(_, timestamp)| std::cmp::Reverse(*timestamp));
        chats
            .into_iter()
            .take(limit)
            .map(|(jid, _)| jid.clone())
            .collect()
    }

    /// The chats of `jids` that the inbox has, each under its id of now: a
    /// phone chat can have joined its LID chat.
    pub(super) fn known_chats(&self, jids: &std::collections::HashSet<String>) -> Vec<String> {
        jids.iter()
            .map(|jid| self.chat_key(jid))
            .filter(|jid| is_inbox_chat(jid) && self.chats.contains_key(jid))
            .collect()
    }

    /// The subject of a group from the server. A known chat gets it and
    /// comes again. A group with no chat here is not added.
    pub(super) fn set_group_name(&mut self, jid: &str, name: &str) -> Option<AdapterEvent> {
        let name = name.trim();
        if !is_group(jid) || name.is_empty() {
            return None;
        }
        let record = self.chats.get_mut(jid)?;
        if record.name.as_deref() == Some(name) {
            return None;
        }
        record.name = Some(name.to_string());
        self.upsert_event(jid)
    }

    /// The groups with no name, the newest activity first.
    pub(super) fn unnamed_groups(&self) -> Vec<String> {
        let mut groups: Vec<(i64, String)> = self
            .chats
            .iter()
            .filter(|(jid, record)| {
                is_group(jid)
                    && record
                        .name
                        .as_deref()
                        .is_none_or(|name| name.trim().is_empty())
            })
            .map(|(jid, record)| (record.timestamp, jid.clone()))
            .collect();
        // The newest chats first: the caller asks for a fixed number of
        // names, and these are the groups the user sees (#539).
        groups.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        groups.into_iter().map(|(_, jid)| jid).collect()
    }

    /// The audio of the message with the handle `file_id`, while the
    /// message is in the cache.
    pub(super) fn voice_media(&self, file_id: i32) -> Option<MediaRef> {
        self.chats.iter().find_map(|(jid, record)| {
            record
                .messages
                .iter()
                .find(|message| {
                    message.voice.is_some() && voice_file_id(jid, &message.id) == file_id
                })
                .and_then(|message| message.voice.as_ref())
                .map(|voice| voice.media.clone())
        })
    }

    /// The video, or the `.gif` file, of the message with the handle
    /// `file_id`, while the message is in the cache.
    pub(super) fn video_media(&self, file_id: i32) -> Option<MediaRef> {
        self.chats.iter().find_map(|(jid, record)| {
            record
                .messages
                .iter()
                .filter(|message| voice_file_id(jid, &message.id) == file_id)
                .find_map(|message| match (&message.video, &message.document) {
                    (Some(video), _) => Some(video.media.clone()),
                    (None, Some(document)) if document.is_gif() => document.media.clone(),
                    _ => None,
                })
        })
    }

    /// The document of the message with the handle `file_id`, while the
    /// message is in the cache: its download reference and its name.
    pub(super) fn document_media(&self, file_id: i32) -> Option<(MediaRef, String)> {
        self.chats.iter().find_map(|(jid, record)| {
            record
                .messages
                .iter()
                .filter(|message| voice_file_id(jid, &message.id) == file_id)
                .find_map(|message| {
                    let document = message.document.as_ref()?;
                    Some((document.media.clone()?, document.name.clone()))
                })
        })
    }

    /// The sticker downloads for the rows in `events`. Each sticker asks
    /// one time: a later row of the same message asks again only after its
    /// image left the cache.
    ///
    /// A photo of a history row asks only when `history_photos` is set: the
    /// chat is open, or the user loads an older page. A history sync at a
    /// pairing does not download every photo.
    ///
    /// A download that failed asks again only with `history_photos`, and
    /// [`MEDIA_TRIES`] times at most in one run: the failure can be a
    /// connection that was down.
    pub(super) fn media_requests(
        &mut self,
        events: &[AdapterEvent],
        history_photos: bool,
    ) -> Vec<MediaRequest> {
        let mut out = Vec::new();
        for event in events {
            let message = match event {
                AdapterEvent::MessageReceived { message }
                | AdapterEvent::MessageReplaced { message, .. } => message,
                _ => continue,
            };
            let Some(jid) = parse_conversation_id(&message.conversation_id) else {
                continue;
            };
            let Some(sticker) = self
                .chats
                .get(jid)
                .and_then(|record| record.messages.iter().find(|row| row.id == message.id))
                .and_then(|row| row.sticker.as_ref())
            else {
                continue;
            };
            if sticker.photo && message.arrival == Arrival::History && !history_photos {
                continue;
            }
            let key = (jid.to_string(), message.id.clone());
            let tries = match self.media.get(&key) {
                None => 0,
                Some(MediaState::Failed(tries)) if history_photos && *tries < MEDIA_TRIES => *tries,
                Some(_) => continue,
            };
            out.push(MediaRequest {
                chat_jid: key.0.clone(),
                id: key.1.clone(),
                media: sticker.media.clone(),
            });
            self.media
                .insert(key, MediaState::Requested(tries.saturating_add(1)));
        }
        out
    }

    /// A sticker download ended. With an image, the row comes again with
    /// it, when the message is still in the cache. A failed download keeps
    /// the "[sticker]" row.
    pub(super) fn finish_media(
        &mut self,
        jid: &str,
        id: &str,
        bytes: Option<Vec<u8>>,
    ) -> Option<AdapterEvent> {
        let jid = &self.chat_key(jid);
        let key = (jid.to_string(), id.to_string());
        let Some(MediaState::Requested(tries)) = self.media.get(&key).cloned() else {
            // A reset dropped the request. The row is gone or new.
            return None;
        };
        let Some(bytes) = bytes.filter(|bytes| !bytes.is_empty() && bytes.len() <= MEDIA_MAX_BYTES)
        else {
            self.media.insert(key, MediaState::Failed(tries));
            return None;
        };
        self.media
            .insert(key.clone(), MediaState::Ready(ImageBytes::new(bytes)));
        self.media_ready.push_back(key);
        while self.media_ready.len() > MEDIA_CACHE {
            if let Some(old) = self.media_ready.pop_front() {
                self.media.remove(&old);
            }
        }
        let message = self
            .chats
            .get(jid)?
            .messages
            .iter()
            .find(|row| row.id == id)?;
        Some(AdapterEvent::MessageReceived {
            message: self.chat_message(message, Arrival::History),
        })
    }

    /// Merge one history-sync chunk. Returns upserts for the chats it touched.
    pub(super) fn apply_history(
        &mut self,
        chats: Vec<HistoryChat>,
        push_names: Vec<(String, String)>,
    ) -> Vec<AdapterEvent> {
        for (jid, name) in push_names {
            let name = name.trim().to_string();
            if !name.is_empty() {
                self.names.insert(jid, name);
            }
        }
        let mut touched = Vec::new();
        for chat in chats {
            if !is_inbox_chat(&chat.jid) {
                continue;
            }
            let jid = self.chat_key(&chat.jid);
            let record = self.chats.entry(jid.clone()).or_default();
            if let Some(name) = chat.name.map(|name| name.trim().to_string())
                && !name.is_empty()
            {
                record.name = Some(name);
            }
            record.history_at = record.history_at.max(chat.timestamp);
            record.timestamp = record.timestamp.max(chat.timestamp);
            if !record.mute_live {
                record.mute = chat.mute;
            }
            let mut added: u32 = 0;
            for mut message in chat.messages {
                remember_name(&mut self.names, &message);
                message.chat_jid.clone_from(&jid);
                record.timestamp = record.timestamp.max(message.timestamp);
                // A history copy carries the server clock (Codex r4132341439).
                record.optimistic.remove(&message.id);
                if record.counts_after_read(&message) {
                    added = added.saturating_add(1);
                }
                if insert_message(&mut record.messages, record.keeps_older, message) {
                    record.history_ended = false;
                }
            }
            // The user reads the open chat, so a later chunk keeps it read.
            // A chat read here changes its count only by new messages (#98):
            // the chunk's count is the phone's, from before the read. Else
            // keep live increments: a chunk can carry an older count.
            if self.open.as_deref() == Some(jid.as_str()) {
                record.mark_read();
            } else if record.read_at.is_some() {
                record.unread = record.unread.saturating_add(added);
            } else {
                record.unread = record.unread.max(chat.unread);
            }
            touched.push(jid);
        }
        touched.sort();
        touched.dedup();
        touched
            .iter()
            .filter_map(|jid| self.upsert_event(jid))
            .collect()
    }

    /// Merge live messages. Every message goes to the UI; unread grows only
    /// for inbound messages outside the open chat.
    /// Live reactions. Each one changes the counts of a cached message. A
    /// reaction to a message that is not in the cache is dropped.
    pub(super) fn apply_reactions(&mut self, reactions: Vec<WaReaction>) -> Vec<AdapterEvent> {
        let mut events = Vec::new();
        for reaction in reactions {
            let jid = self.chat_key(&reaction.chat_jid);
            let Some(message) = self.chats.get_mut(&jid).and_then(|record| {
                record
                    .messages
                    .iter_mut()
                    .find(|row| row.id == reaction.target_id)
            }) else {
                continue;
            };
            set_reaction(&mut message.reactions, &reaction.reactor, &reaction.emoji);
            let reactions = message.reactions.clone();
            events.push(AdapterEvent::MessageReactions {
                protocol: ProtocolId::WhatsApp,
                conversation_id: conversation_id(&jid),
                message_id: reaction.target_id.clone(),
                reactions: self.reaction_counts(&reactions),
            });
        }
        events
    }

    /// The key and text of a cached message that the server has. A pending
    /// send has no server id yet.
    pub(super) fn target(&self, jid: &str, id: &str) -> Option<TargetRef> {
        let jid = &self.chat_key(jid);
        if id.starts_with(PENDING_PREFIX) {
            return None;
        }
        let message = self
            .chats
            .get(jid)?
            .messages
            .iter()
            .find(|row| row.id == id)?;
        Some(TargetRef {
            id: message.id.clone(),
            from_me: message.from_me,
            sender_jid: message.sender_jid.clone(),
            body: message.body.clone(),
            timestamp: message.timestamp,
        })
    }

    /// A copy of a cached message that the server has, for a forward. A
    /// pending send has no server id yet.
    pub(super) fn message(&self, jid: &str, id: &str) -> Option<WaMessage> {
        let jid = &self.chat_key(jid);
        if id.starts_with(PENDING_PREFIX) {
            return None;
        }
        self.chats
            .get(jid)?
            .messages
            .iter()
            .find(|row| row.id == id)
            .cloned()
    }

    /// Add the forward `id` of `source` to the chat `jid` as an own
    /// message, with the media of the source and no reaction, reply, or
    /// quote. The row keeps the local clock until the server copy comes.
    /// Returns the row and the chat upsert.
    pub(super) fn record_forward(
        &mut self,
        jid: &str,
        source: &WaMessage,
        id: String,
        now: i64,
    ) -> Vec<AdapterEvent> {
        let jid = &self.chat_key(jid);
        let row = WaMessage {
            lost_media: false,
            chat_jid: jid.to_string(),
            id: id.clone(),
            from_me: true,
            sender_name: None,
            sender_jid: None,
            sender_alt: None,
            timestamp: now,
            reactions: Vec::new(),
            reply_to: None,
            quote: None,
            ..source.clone()
        };
        let events = self.apply_messages(vec![row]);
        if let Some(record) = self.chats.get_mut(jid) {
            record.optimistic.insert(id);
        }
        events
    }

    /// Mark the cached message `id` as a reply to `reply_to`. Returns the new
    /// row.
    pub(super) fn set_reply(
        &mut self,
        jid: &str,
        id: &str,
        reply_to: &str,
    ) -> Option<AdapterEvent> {
        let jid = &self.chat_key(jid);
        let message = self
            .chats
            .get_mut(jid)?
            .messages
            .iter_mut()
            .find(|row| row.id == id)?;
        message.reply_to = Some(reply_to.to_owned());
        let message = message.clone();
        Some(AdapterEvent::MessageReceived {
            message: self.chat_message(&message, Arrival::History),
        })
    }

    /// Drop one message from the cache. The row leaves the thread.
    pub(super) fn remove_message(&mut self, jid: &str, id: &str) -> AdapterEvent {
        let jid = &self.chat_key(jid);
        if let Some(record) = self.chats.get_mut(jid) {
            record.messages.retain(|row| row.id != id);
        }
        AdapterEvent::MessagesRemoved {
            protocol: ProtocolId::WhatsApp,
            conversation_id: conversation_id(jid),
            message_ids: vec![id.to_owned()],
        }
    }

    pub(super) fn apply_fetched(&mut self, jid: &str, messages: Vec<WaMessage>) {
        if messages.is_empty() || !is_inbox_chat(jid) {
            return;
        }
        let jid = &self.chat_key(jid);
        for message in &messages {
            remember_name(&mut self.names, message);
        }
        let record = self.chats.entry(jid.to_string()).or_default();
        record.keeps_older = true;
        // A row older than the cache shows that the chat did not end where
        // the phone said earlier. The caller marks the end of this page
        // after this call.
        let oldest = record.messages.first().map(|row| row.timestamp);
        if oldest.is_some_and(|oldest| messages.iter().any(|row| row.timestamp < oldest)) {
            record.history_ended = false;
        }
        for mut message in messages {
            if message.id.is_empty() {
                continue;
            }
            message.chat_jid.clone_from(jid);
            record.optimistic.remove(&message.id);
            record.timestamp = record.timestamp.max(message.timestamp);
            if insert_message(&mut record.messages, record.keeps_older, message) {
                record.history_ended = false;
            }
        }
    }

    pub(super) fn apply_messages(&mut self, messages: Vec<WaMessage>) -> Vec<AdapterEvent> {
        let mut events = Vec::new();
        for mut message in messages {
            if !is_inbox_chat(&message.chat_jid) || message.id.is_empty() {
                continue;
            }
            let jid = self.chat_key(&message.chat_jid);
            let title_before = self.chats.get(&jid).map(|record| self.title(&jid, record));
            let renamed_sender = remember_name(&mut self.names, &message);
            let new_pair = self.learn_sender_pair(&message);
            if let Some((lid, phone)) = &new_pair {
                events.extend(self.join_chats(lid, phone));
            }
            // The new pair can give the chat its LID.
            let jid = self.chat_key(&message.chat_jid);
            let is_open = self.open.as_deref() == Some(jid.as_str());
            let record = self.chats.entry(jid.clone()).or_default();
            message.chat_jid.clone_from(&jid);
            // A live copy carries the server clock (Codex r4132341439).
            record.optimistic.remove(&message.id);
            let known = record.messages.iter().any(|row| row.id == message.id);
            // A mute that ended by its time: the row goes first, so this
            // message sees the chat as not muted.
            let mute_ended = !known && matches!(record.mute, Mute::UntilMs(end) if end <= now_ms());
            if mute_ended {
                // Once: a later message sends no extra row (#168 item 13).
                record.mute = Mute::Off;
            }
            // A repeat of a stored id is a refresh. Only the first sight of a
            // pushed message is live, so a history replay cannot notify (#32).
            let arrival = if known {
                Arrival::History
            } else {
                Arrival::Live
            };
            // After a local read, an id counts once: a redelivery after its
            // row left the capped cache is not new (Codex r4131622220). Only
            // an id that can count goes into `handled`, and the history rule
            // applies (#158 review).
            let counts = !known
                && !message.from_me
                && !is_open
                && (record.read_at.is_none() || record.counts_after_read(&message));
            if counts {
                record.unread = record.unread.saturating_add(1);
            }
            record.timestamp = record.timestamp.max(message.timestamp);
            if insert_message(&mut record.messages, record.keeps_older, message.clone()) {
                record.history_ended = false;
            }
            if is_open {
                record.mark_read();
            } else if message.from_me && !known {
                // The user wrote this on another device, so the user saw
                // the chat there up to this message.
                record.read_up_to(message.timestamp);
            }
            // A new chat, or a name that this message brings, goes to the
            // shell before the message, so its notification has the name.
            let title_now = self.chats.get(&jid).map(|record| self.title(&jid, record));
            let renamed = title_before != title_now;
            if (mute_ended || renamed)
                && let Some(upsert) = self.upsert_event(&jid)
            {
                events.push(upsert);
            }
            // The other chat of the same person can have its name now.
            if let Some((lid, phone)) = new_pair {
                events.extend(
                    self.person_rows(vec![lid, phone])
                        .into_iter()
                        .filter(|row| !matches!(row, AdapterEvent::ConversationUpsert { conversation } if conversation.id == conversation_id(&jid))),
                );
            }
            // The older rows of this person show the new name too.
            if is_open && renamed_sender {
                let user = HashSet::from([message.sender().to_owned()]);
                events.extend(self.open_rows_of(&user).into_iter().filter(|row| {
                    !matches!(row, AdapterEvent::MessageReceived { message: row } if row.id == message.id)
                }));
            }
            events.push(AdapterEvent::MessageReceived {
                message: self.chat_message(&message, arrival),
            });
            if let Some(upsert) = self.upsert_event(&jid) {
                events.push(upsert);
            }
        }
        events
    }

    /// Newest chats first, at most [`CHAT_PAGE`].
    /// The first page of the chat list: newest first, at most [`CHAT_PAGE`].
    /// Starts the page cursor again.
    pub(super) fn chat_page(&mut self) -> Vec<AdapterEvent> {
        self.listed = 0;
        self.next_chat_page()
    }

    /// The next page after the chats already sent (Codex r4103855629). Empty
    /// after the last page. A chat that moved between pages can come twice;
    /// an upsert is idempotent. New activity sends its own upsert anyway.
    pub(super) fn next_chat_page(&mut self) -> Vec<AdapterEvent> {
        let mut jids: Vec<&String> = self.chats.keys().collect();
        jids.sort_by(|a, b| {
            let left = self.chats.get(*a).map_or(0, |row| row.timestamp);
            let right = self.chats.get(*b).map_or(0, |row| row.timestamp);
            right.cmp(&left).then_with(|| a.cmp(b))
        });
        let page: Vec<AdapterEvent> = jids
            .into_iter()
            .skip(self.listed)
            .take(CHAT_PAGE)
            .filter_map(|jid| self.upsert_event(jid))
            .collect();
        self.listed += page.len();
        page
    }

    /// Mark a chat open and read. Returns the upsert and the latest messages.
    pub(super) fn open_chat(&mut self, jid: &str) -> Option<Vec<AdapterEvent>> {
        let jid = &self.chat_key(jid);
        let record = self.chats.get_mut(jid)?;
        record.mark_read();
        self.open = Some(jid.to_string());
        let mut events = Vec::new();
        if let Some(upsert) = self.upsert_event(jid) {
            events.push(upsert);
        }
        let record = self.chats.get(jid)?;
        let skip = record.messages.len().saturating_sub(OPEN_CHAT_MESSAGES);
        events.extend(record.messages.iter().skip(skip).map(|message| {
            AdapterEvent::MessageReceived {
                message: self.chat_message(message, Arrival::History),
            }
        }));
        Some(events)
    }

    pub(super) fn older_decision(&self, jid: &str, before: &str, limit: usize) -> OlderDecision {
        let jid = &self.chat_key(jid);
        let Some(record) = self.chats.get(jid) else {
            return OlderDecision::closed();
        };
        let Some(end) = record.messages.iter().position(|row| row.id == before) else {
            return OlderDecision::closed();
        };
        let anchor = &record.messages[end];
        let start = end.saturating_sub(limit);
        let events = record.messages[start..end]
            .iter()
            .map(|message| AdapterEvent::MessageReceived {
                message: self.chat_message(message, Arrival::History),
            })
            .collect();
        OlderDecision {
            events,
            more_cached: start > 0,
            anchor: Some(HistoryAnchor {
                id: anchor.id.clone(),
                from_me: anchor.from_me,
                timestamp: anchor.timestamp,
            }),
            ended: record.history_ended,
        }
    }

    pub(super) fn history_row(&self, message: &WaMessage) -> AdapterEvent {
        let mut message = message.clone();
        message.chat_jid = self.chat_key(&message.chat_jid);
        AdapterEvent::MessageReceived {
            message: self.chat_message(&message, Arrival::History),
        }
    }

    pub(super) fn mark_history_ended(&mut self, jid: &str) {
        let jid = &self.chat_key(jid);
        if let Some(record) = self.chats.get_mut(jid) {
            record.history_ended = true;
        }
    }

    /// The chat the user looks at now (`None`: no WhatsApp chat). Messages
    /// in the viewed chat do not raise unread; a chat the user left counts
    /// again. Viewing a known chat marks it read and returns its upsert.
    pub(super) fn view(&mut self, jid: Option<&str>) -> Option<AdapterEvent> {
        let jid = jid.map(|jid| self.chat_key(jid));
        // The chat the user leaves was read up to its newest message. Same
        // rule as an open chat, so its seen ids stay handled (#158 review).
        if let Some(left) = self.open.take()
            && Some(&left) != jid.as_ref()
            && let Some(record) = self.chats.get_mut(&left)
        {
            record.mark_read();
        }
        self.open.clone_from(&jid);
        let jid = jid?;
        let record = self.chats.get_mut(&jid)?;
        let had_unread = record.unread > 0;
        record.mark_read();
        if had_unread {
            self.upsert_event(&jid)
        } else {
            None
        }
    }

    /// Mark every message of one chat read, from the menu of its row. The
    /// open chat does not change. Returns the new row when the count changed.
    pub(super) fn mark_chat_read(&mut self, jid: &str) -> Option<AdapterEvent> {
        let jid = &self.chat_key(jid);
        let record = self.chats.get_mut(jid)?;
        if record.unread == 0 {
            return None;
        }
        record.mark_read();
        self.upsert_event(jid)
    }

    #[must_use]
    pub(super) fn knows_chat(&self, jid: &str) -> bool {
        self.chats.contains_key(&self.chat_key(jid))
    }

    /// The cached messages whose body holds `query`, upper and lower case
    /// equal (#536): one chat when `jid` names it, every chat otherwise.
    /// WhatsApp has no server search, so only the cache answers: the
    /// newest messages of each chat, and the pages the user fetched. The
    /// hits are newest first, at most [`FOUND_MESSAGES_LIMIT`]. Sender
    /// ids and message ids are those of the rows in a thread. The text is cut
    /// around the match. No log line has the query.
    pub(super) fn search(&self, jid: Option<&str>, query: &str) -> Vec<FoundMessage> {
        let text = query.trim();
        let needle = text.to_lowercase();
        if needle.is_empty() {
            return Vec::new();
        }
        let records: Vec<&ChatRecord> = match jid {
            // The command can still have the older JID of the chat.
            Some(jid) => self.chats.get(&self.chat_key(jid)).into_iter().collect(),
            None => self.chats.values().collect(),
        };
        let mut hits = Vec::new();
        for record in records {
            for message in record.messages.iter().rev() {
                // The stored body holds a mention as its numeric JID. The
                // row holds the name the user sees. Either text answers.
                // A row costs work, so build it only for a hit, or for a
                // miss that a mention could still resolve into a hit.
                let stored = message.body.to_lowercase().contains(&needle);
                if !stored && message.mentions.is_empty() && !message.body.contains('@') {
                    continue;
                }
                let row = self.chat_message(message, Arrival::History);
                let shown = row.body.to_lowercase().contains(&needle);
                if !shown && !stored {
                    continue;
                }
                // The snippet comes from the text that matched. A document
                // with no caption keeps its file name only in the stored
                // body: its row shows the file and clears the body.
                let source = if shown { &row.body } else { &message.body };
                hits.push(FoundMessage {
                    conversation_id: row.conversation_id,
                    message_id: row.id.clone(),
                    topic: None,
                    sender_id: row.sender_id,
                    outbound: row.outbound,
                    sent_at: row.sent_at,
                    text: FoundMessage::cut_text(source, text),
                });
            }
        }
        // A stable sort: the hits of one chat keep their newest-first order.
        hits.sort_by_key(|hit| std::cmp::Reverse(hit.sent_at));
        hits.truncate(FOUND_MESSAGES_LIMIT);
        hits
    }

    /// Show an outgoing message at once under a local id. The send result
    /// replaces it with [`Self::confirm_send`] or marks it failed with
    /// [`Self::fail_send`].
    /// Returns the local id, the pending row, and the chat upsert. The shell
    /// takes the sidebar preview and order from the upsert.
    pub(super) fn begin_send(
        &mut self,
        jid: &str,
        body: &str,
        now: i64,
    ) -> (String, AdapterEvent, Option<AdapterEvent>) {
        let jid = &self.chat_key(jid);
        self.next_pending += 1;
        let pending = format!("{PENDING_PREFIX}{}", self.next_pending);
        let message = WaMessage {
            lost_media: false,
            chat_jid: jid.to_string(),
            id: pending.clone(),
            from_me: true,
            sender_name: None,
            sender_jid: None,
            sender_alt: None,
            body: body.to_string(),
            timestamp: now,
            sticker: None,
            voice: None,
            video: None,
            document: None,
            reactions: Vec::new(),
            quote: None,
            reply_to: None,
            mentions: Vec::new(),
            link: None,
            mentions_me: false,
        };
        let record = self.chats.entry(jid.to_string()).or_default();
        record.timestamp = record.timestamp.max(now);
        if insert_message(&mut record.messages, record.keeps_older, message.clone()) {
            record.history_ended = false;
        }
        (
            pending,
            AdapterEvent::MessageReceived {
                message: self.chat_message(&message, Arrival::History),
            },
            self.upsert_event(jid),
        )
    }

    /// The download reference of the first file of a media send, for its
    /// pending row. The row then shows its photo, or plays its video, and
    /// the chat cache keeps the reference.
    pub(super) fn set_sent_media(
        &mut self,
        jid: &str,
        pending: &str,
        sticker: Option<Sticker>,
        video: Option<Video>,
    ) {
        let jid = &self.chat_key(jid);
        if let Some(row) = self
            .chats
            .get_mut(jid)
            .and_then(|record| record.messages.iter_mut().find(|row| row.id == pending))
        {
            row.sticker = sticker;
            row.video = video;
        }
    }

    /// The pending row `pending` is a send of photos or videos.
    pub(super) fn mark_media_send(&mut self, jid: &str, pending: &str) {
        let jid = &self.chat_key(jid);
        if let Some(record) = self.chats.get_mut(jid) {
            record.media_sends.insert(pending.to_string());
        }
    }

    pub(super) fn confirm_send(
        &mut self,
        jid: &str,
        pending: &str,
        server_id: String,
    ) -> Vec<AdapterEvent> {
        let jid = &self.chat_key(jid);
        let Some(record) = self.chats.get_mut(jid) else {
            return Vec::new();
        };
        // An echo may already be stored under the server id, with its clock.
        // Keep that row. Renaming the pending row onto the same id and keeping
        // the first copy drops the echo when the local clock is behind, and
        // the read point then treats the local clock as server time (Codex
        // r4132803796).
        let server_copy = record
            .messages
            .iter()
            .find(|row| row.id == server_id && row.id != pending)
            .cloned();
        let Some(pending_at) = record.messages.iter().position(|row| row.id == pending) else {
            return Vec::new();
        };
        record.failed.remove(pending);
        // An id whose row left the cache has no clock to skip (#158 review).
        record
            .optimistic
            .retain(|id| record.messages.iter().any(|row| row.id == *id));
        let message = if let Some(server) = server_copy {
            record.messages.remove(pending_at);
            // The pending row moved the chat time to the local clock; the
            // echo keeps the server clock (#168 item 7).
            record.restore_time();
            server
        } else {
            let row = &mut record.messages[pending_at];
            row.id.clone_from(&server_id);
            let message = row.clone();
            // The row keeps the local clock until a server copy arrives.
            record.optimistic.insert(server_id);
            message
        };
        let mut events = vec![AdapterEvent::MessageReplaced {
            protocol: ProtocolId::WhatsApp,
            conversation_id: conversation_id(jid),
            old_id: pending.to_string(),
            message: self.chat_message(&message, Arrival::History),
        }];
        events.extend(self.upsert_event(jid));
        events
    }

    /// Remove the row of a new send that the server did not accept. The
    /// text stays in the compose field (`SendRejected`), so no failed row
    /// stays next to it (#98).
    pub(super) fn drop_send(&mut self, jid: &str, pending: &str) -> Vec<AdapterEvent> {
        let jid = &self.chat_key(jid);
        let Some(record) = self.chats.get_mut(jid) else {
            return Vec::new();
        };
        let before = record.messages.len();
        record.messages.retain(|row| row.id != pending);
        record.failed.remove(pending);
        if record.messages.len() == before {
            return Vec::new();
        }
        // The send moved the chat time; the dropped row takes it back.
        record.restore_time();
        let mut events = vec![AdapterEvent::MessagesRemoved {
            protocol: ProtocolId::WhatsApp,
            conversation_id: conversation_id(jid),
            message_ids: vec![pending.to_string()],
        }];
        events.extend(self.upsert_event(jid));
        events
    }

    /// Keep the row and mark it failed, so the user can resend it.
    pub(super) fn fail_send(&mut self, jid: &str, pending: &str) -> Vec<AdapterEvent> {
        let jid = &self.chat_key(jid);
        let Some(record) = self.chats.get_mut(jid) else {
            return Vec::new();
        };
        if !record.messages.iter().any(|row| row.id == pending) {
            return Vec::new();
        }
        record.failed.insert(pending.to_string());
        vec![delivery_event(jid, pending, Delivery::Failed)]
    }

    /// A failed outgoing row goes back to pending. Returns its body and the
    /// delivery event, or `None` when the row is not a failed send.
    pub(super) fn retry_send(&mut self, jid: &str, id: &str) -> Option<(String, AdapterEvent)> {
        let jid = &self.chat_key(jid);
        let record = self.chats.get_mut(jid)?;
        if record.media_sends.contains(id) {
            return None;
        }
        if !record.failed.remove(id) {
            return None;
        }
        let body = record
            .messages
            .iter()
            .find(|row| row.id == id)?
            .body
            .clone();
        Some((body, delivery_event(jid, id, Delivery::Pending)))
    }

    /// A new connection to the server starts: a reconnect or a new link
    /// (#168 item 12). The phone can change a mute while thinwire is
    /// offline, so a history value may be newer than a live change of the
    /// last connection. A live change of the new connection still wins over
    /// a later chunk. Call it before the first event of the connection: a
    /// reconnect can send `History` before `Connected` (Codex r4138502149).
    pub(super) fn new_connection(&mut self) {
        // The store can know a mapping now that it did not know before.
        self.phone_asks.clear();
        for record in self.chats.values_mut() {
            record.mute_live = false;
        }
    }

    /// End every timed mute whose end passed (#168 item 13). The record
    /// becomes [`Mute::Off`] and sends one row, so the shell counts its
    /// unread messages again (window title).
    pub(super) fn expire_mutes(&mut self, now_ms: i64) -> Vec<AdapterEvent> {
        let mut ended: Vec<String> = self
            .chats
            .iter_mut()
            .filter(|(_, record)| matches!(record.mute, Mute::UntilMs(end) if end <= now_ms))
            .map(|(jid, record)| {
                record.mute = Mute::Off;
                jid.clone()
            })
            .collect();
        ended.sort();
        ended
            .iter()
            .filter_map(|jid| self.upsert_event(jid))
            .collect()
    }

    /// The earliest end of a timed mute, in Unix milliseconds.
    pub(super) fn next_mute_end(&self) -> Option<i64> {
        self.chats
            .values()
            .filter_map(|record| match record.mute {
                Mute::UntilMs(end) => Some(end),
                Mute::Off | Mute::Forever => None,
            })
            .min()
    }

    /// A live mute change from the phone. Returns the new row.
    pub(super) fn apply_mute(&mut self, jid: &str, mute: Mute) -> Option<AdapterEvent> {
        if !is_inbox_chat(jid) {
            return None;
        }
        let jid = &self.chat_key(jid);
        let record = self.chats.entry(jid.to_string()).or_default();
        record.mute = mute;
        record.mute_live = true;
        self.upsert_event(jid)
    }

    /// Another device of this account read the chat `jid` up to `at` (Unix
    /// seconds). The row goes out when its count changes. A chat that the
    /// inbox does not have gets no row.
    pub(super) fn read_elsewhere(&mut self, jid: &str, at: i64) -> Option<AdapterEvent> {
        let key = self.chat_key(jid);
        let record = self.chats.get_mut(&key)?;
        let before = record.unread;
        record.read_up_to(at);
        if record.unread == before {
            return None;
        }
        self.upsert_event(&key)
    }

    fn upsert_event(&self, jid: &str) -> Option<AdapterEvent> {
        let record = self.chats.get(jid)?;
        let title = self.title(jid, record);
        let preview = record
            .messages
            .last()
            .map(|message| {
                preview(
                    &self
                        .with_mentions(&message.body, &self.mentions_of(message))
                        .0,
                )
            })
            .unwrap_or_default();
        Some(AdapterEvent::ConversationUpsert {
            conversation: Conversation {
                protocol: ProtocolId::WhatsApp,
                id: conversation_id(jid),
                participant: if is_group(jid) {
                    "Group".into()
                } else {
                    title.clone()
                },
                title,
                preview,
                unread: record.unread,
                order: record.timestamp,
                last_at: record.timestamp,
                is_group: is_group(jid),
                writable: true,
                placeholder: false,
                muted: record.mute.is_on(now_ms()),
                has_topics: false,
                avatar: Default::default(),
                mentions_notify: false,
            },
        })
    }

    fn title(&self, jid: &str, record: &ChatRecord) -> String {
        if is_group(jid) {
            return record
                .name
                .clone()
                .or_else(|| self.names.get(jid).cloned())
                .unwrap_or_else(|| fallback_label(jid));
        }
        self.person_name(jid)
            .unwrap_or_else(|| self.fallback_label(jid))
    }

    /// The chat and the name of a person or a group that calls. `phone` is
    /// the phone JID of a caller with a LID. A caller with no chat gets the
    /// id of the chat that a first message makes.
    pub(super) fn call_peer(&self, jid: &str, phone: Option<&str>) -> super::calls::Peer {
        let chat = [Some(jid), phone, self.alt_jid(jid)]
            .into_iter()
            .flatten()
            .find(|candidate| self.chats.contains_key(*candidate))
            .map_or_else(|| self.chat_key(jid), str::to_owned);
        let chat = chat.as_str();
        let title = match phone {
            Some(phone) if self.person_name(chat).is_none() => self
                .person_name(phone)
                .unwrap_or_else(|| fallback_label(phone)),
            _ => match self.chats.get(chat) {
                Some(record) => self.title(chat, record),
                None => self
                    .person_name(chat)
                    .unwrap_or_else(|| self.fallback_label(chat)),
            },
        };
        super::calls::Peer {
            conversation_id: conversation_id(chat),
            title,
        }
    }

    /// The other JID of a one-to-one chat, for a picture lookup that the
    /// first JID did not answer.
    pub(super) fn other_jid(&self, jid: &str) -> Option<String> {
        self.alt_jid(jid).map(str::to_owned)
    }

    /// The key of the kept picture of a chat or a person. One person has
    /// one picture, under the LID or the phone JID.
    fn picture_key<'a>(&'a self, jid: &'a str) -> Option<&'a str> {
        [Some(jid), self.alt_jid(jid)]
            .into_iter()
            .flatten()
            .find(|key| self.pictures.get(key).is_some())
    }

    /// The kept picture of a chat or a person, and the version of its bytes.
    pub(super) fn picture(&self, jid: &str) -> Option<(u64, &SavedPicture)> {
        self.pictures.get(self.picture_key(jid)?)
    }

    /// WhatsApp must answer for this picture: there is none, or its last
    /// check is a day old.
    pub(super) fn picture_due(&self, jid: &str, now: i64) -> bool {
        self.picture(jid)
            .is_none_or(|(_, picture)| super::pictures::is_due(picture.checked, now))
    }

    pub(super) fn keep_picture(&mut self, jid: &str, picture: SavedPicture) {
        let key = self.picture_key(jid).unwrap_or(jid).to_owned();
        self.pictures.put(&key, picture);
    }

    /// Set the time of the last check. 0 asks for a check at the next use.
    pub(super) fn set_picture_checked(&mut self, jid: &str, now: i64) {
        if let Some(key) = self.picture_key(jid).map(str::to_owned) {
            self.pictures.set_checked(&key, now);
        }
    }

    pub(super) fn drop_picture(&mut self, jid: &str) {
        while let Some(key) = self.picture_key(jid).map(str::to_owned) {
            self.pictures.remove(&key);
        }
    }

    /// The other JID of a person: the phone JID of a LID, or the LID of a
    /// phone JID, when the inbox knows the pair.
    fn alt_jid(&self, jid: &str) -> Option<&str> {
        self.phones
            .get(jid)
            .or_else(|| self.lids.get(jid))
            .map(String::as_str)
    }

    /// The JID of the one chat with the account of `jid`. The LID is the id
    /// of a WhatsApp account, so the chat has the LID when the inbox knows
    /// it. The phone JID is the older name of the same chat.
    pub(super) fn chat_key(&self, jid: &str) -> String {
        self.account_jid(jid).to_owned()
    }

    /// Put the chat of a phone JID into the chat of its LID. The app hears
    /// that the chat has another id, so an open thread, a draft, and a mute
    /// go with it.
    fn join_chats(&mut self, lid: &str, phone: &str) -> Vec<AdapterEvent> {
        if self.open.as_deref() == Some(phone) {
            self.open = Some(lid.to_owned());
        }
        let Some(old) = self.chats.remove(phone) else {
            return Vec::new();
        };
        let keys: Vec<(String, String)> = self
            .media
            .keys()
            .filter(|(jid, _)| jid == phone)
            .cloned()
            .collect();
        for key in keys {
            if let Some(state) = self.media.remove(&key) {
                self.media.entry((lid.to_owned(), key.1)).or_insert(state);
            }
        }
        for key in &mut self.media_ready {
            if key.0 == phone {
                key.0 = lid.to_owned();
            }
        }
        // The chat list has one row less: the next page skips no chat.
        self.listed = self.listed.saturating_sub(1);
        let is_open = self.open.as_deref() == Some(lid);
        let record = self.chats.entry(lid.to_owned()).or_default();
        let moved = record.absorb(old, lid);
        if is_open {
            record.mark_read();
        }
        let mut events: Vec<AdapterEvent> = self.upsert_event(lid).into_iter().collect();
        events.push(moved_event(lid, phone));
        if is_open && let Some(record) = self.chats.get(lid) {
            events.extend(
                record
                    .messages
                    .iter()
                    .filter(|row| moved.contains(&row.id))
                    .map(|row| AdapterEvent::MessageReceived {
                        message: self.chat_message(row, Arrival::History),
                    }),
            );
        }
        events
    }

    /// The old id of each LID chat. A join before the app listens, for
    /// example of a saved cache, sends no event: the app hears it here.
    pub(super) fn moved_chats(&self) -> Vec<AdapterEvent> {
        let mut pairs: Vec<(&String, &String)> = self
            .phones
            .iter()
            .filter(|(lid, _)| self.chats.contains_key(*lid))
            .collect();
        pairs.sort();
        pairs
            .into_iter()
            .map(|(lid, phone)| moved_event(lid, phone))
            .collect()
    }

    /// Keep a LID and its phone JID. Returns `true` when the pair is new.
    fn learn_pair(&mut self, lid: &str, phone: &str) -> bool {
        if !is_lid(lid) || !phone.ends_with(PHONE_SERVER) {
            return false;
        }
        if self.phones.get(lid).map(String::as_str) == Some(phone) {
            return false;
        }
        if let Some(old) = self.phones.insert(lid.to_owned(), phone.to_owned()) {
            self.lids.remove(&old);
        }
        self.lids.insert(phone.to_owned(), lid.to_owned());
        true
    }

    /// Keep the LID and phone JID pair of a live sender. Returns the pair
    /// when it is new.
    fn learn_sender_pair(&mut self, message: &WaMessage) -> Option<(String, String)> {
        let (Some(jid), Some(alt)) = (&message.sender_jid, &message.sender_alt) else {
            return None;
        };
        let (lid, phone) = if is_lid(jid) { (jid, alt) } else { (alt, jid) };
        self.learn_pair(lid, phone)
            .then(|| (lid.clone(), phone.clone()))
    }

    /// The address-book name of a person. Tries the JID, then its other JID.
    fn contact_name(&self, jid: &str) -> Option<String> {
        [Some(jid), self.alt_jid(jid)]
            .into_iter()
            .flatten()
            .find_map(|candidate| self.contacts.get(candidate))
            .filter(|name| !name.trim().is_empty())
            .cloned()
    }

    /// The name of a person: an address-book name, then the name of the
    /// one-to-one chat, then a push name. Each step tries the JID, then its
    /// other JID (the LID or the phone JID).
    fn person_name(&self, jid: &str) -> Option<String> {
        let candidates: Vec<&str> = [Some(jid), self.alt_jid(jid)]
            .into_iter()
            .flatten()
            .filter(|candidate| !is_group(candidate))
            .collect();
        let named = |name: Option<&String>| name.filter(|name| !name.trim().is_empty()).cloned();
        self.contact_name(jid)
            .or_else(|| {
                candidates.iter().find_map(|candidate| {
                    named(
                        self.chats
                            .get(*candidate)
                            .and_then(|record| record.name.as_ref()),
                    )
                })
            })
            .or_else(|| {
                candidates
                    .iter()
                    .find_map(|candidate| named(self.names.get(*candidate)))
            })
    }

    /// The counts of each emoji, with the name of each person: a known name,
    /// else the phone number.
    fn reaction_counts(&self, reactions: &[(String, String)]) -> Vec<thinwire_protocol::Reaction> {
        reaction_counts(reactions, |jid| {
            self.person_name(jid)
                .unwrap_or_else(|| self.fallback_label(jid))
        })
    }

    /// The quote of a reply for the app: the id of its sender, as for a
    /// sender of a row, and its text.
    fn reply_quote(&self, quote: &Quote) -> thinwire_protocol::ReplyQuote {
        thinwire_protocol::ReplyQuote {
            sender_id: quote
                .sender_jid
                .as_deref()
                .map(|jid| user_id(self.account_jid(jid))),
            text: quote.text.clone(),
        }
    }

    /// The label of a person with no name: the phone number. A LID shows
    /// its phone number when the inbox knows it.
    fn fallback_label(&self, jid: &str) -> String {
        match self.phones.get(jid) {
            Some(phone) if is_lid(jid) => fallback_label(phone),
            _ => fallback_label(jid),
        }
    }

    /// Address-book contacts from the phone. A contact with a name names
    /// its JID, its LID, and its phone JID. A contact with no name removes
    /// these names. Returns the rows whose chat is one of these JIDs.
    pub(super) fn apply_contacts(&mut self, contacts: Vec<WaContact>) -> Vec<AdapterEvent> {
        let mut touched: Vec<String> = Vec::new();
        let mut rows = Vec::new();
        for contact in contacts {
            let mut keys: Vec<String> = [Some(contact.jid), contact.lid, contact.phone]
                .into_iter()
                .flatten()
                .map(|jid| jid.trim().to_owned())
                .filter(|jid| !jid.is_empty() && !is_group(jid))
                .collect();
            // A removal names only one JID: the other JID loses its name too.
            let alts: Vec<String> = keys
                .iter()
                .filter_map(|jid| self.alt_jid(jid).map(str::to_owned))
                .collect();
            keys.extend(alts);
            keys.sort();
            keys.dedup();
            let lid = keys.iter().find(|jid| is_lid(jid)).cloned();
            let phone = keys.iter().find(|jid| jid.ends_with(PHONE_SERVER)).cloned();
            if let (Some(lid), Some(phone)) = (&lid, &phone) {
                self.learn_pair(lid, phone);
            }
            let name = contact
                .name
                .map(|name| name.trim().to_owned())
                .filter(|name| !name.is_empty());
            for key in &keys {
                match &name {
                    Some(name) => {
                        self.contacts.insert(key.clone(), name.clone());
                    }
                    None => {
                        self.contacts.remove(key);
                    }
                }
            }
            // After the name, so the row of the one chat has it.
            if let (Some(lid), Some(phone)) = (&lid, &phone) {
                rows.extend(self.join_chats(lid, phone));
            }
            touched.extend(keys);
        }
        let users: HashSet<String> = touched.iter().cloned().collect();
        rows.extend(self.person_rows(touched));
        rows.extend(self.open_rows_of(&users));
        rows
    }

    /// The rows of the one-to-one chats of these JIDs and of their other
    /// JIDs, each one time.
    fn person_rows(&self, jids: Vec<String>) -> Vec<AdapterEvent> {
        let mut chats: Vec<String> = jids
            .iter()
            .flat_map(|jid| [Some(jid.as_str()), self.alt_jid(jid)])
            .flatten()
            .filter(|jid| self.chats.contains_key(*jid))
            .map(str::to_owned)
            .collect();
        chats.sort();
        chats.dedup();
        chats
            .iter()
            .filter_map(|jid| self.upsert_event(jid))
            .collect()
    }

    /// The name of a mentioned JID: an address-book name, the chat name of
    /// that person, or a push name. A LID also tries its phone JID.
    fn mention_name(&self, jid: &str) -> Option<String> {
        self.person_name(jid)
    }

    /// The one-to-one chat with a mentioned JID, when the inbox has it.
    fn mention_chat(&self, jid: &str) -> Option<String> {
        let phone = self.alt_jid(jid);
        [Some(jid), phone]
            .into_iter()
            .flatten()
            .find(|candidate| !is_group(candidate) && self.chats.contains_key(*candidate))
            .map(conversation_id)
    }

    /// The JIDs that `message` mentions. A row saved before mentions were
    /// kept has no list: each "@" and a long run of digits in its body is
    /// then a mention. A known phone JID with these digits is that person,
    /// else the digits are a LID.
    fn mentions_of(&self, message: &WaMessage) -> Vec<String> {
        if !message.mentions.is_empty() {
            return message.mentions.clone();
        }
        let mut jids: Vec<String> = Vec::new();
        for user in body_mentions(&message.body) {
            let phone = format!("{user}{PHONE_SERVER}");
            let jid = if self.chats.contains_key(&phone)
                || self.names.contains_key(&phone)
                || self.lids.contains_key(&phone)
            {
                phone
            } else {
                format!("{user}@lid")
            };
            if !jids.contains(&jid) {
                jids.push(jid);
            }
        }
        jids
    }

    /// `body` with "@" and the name for each "@" and user part of a
    /// mentioned JID, and the byte range and chat of each mention. A
    /// mention with no known name keeps its text.
    fn with_mentions(
        &self,
        body: &str,
        mentions: &[String],
    ) -> (String, Vec<(usize, usize, Option<String>)>) {
        if mentions.is_empty() || !body.contains('@') {
            return (body.to_owned(), Vec::new());
        }
        // Longest user part first, so "@123" does not take "@1234".
        let mut users: Vec<(&str, &String)> = mentions
            .iter()
            .filter_map(|jid| Some((jid_user(jid)?, jid)))
            .collect();
        users.sort_by_key(|(user, _)| std::cmp::Reverse(user.len()));
        let mut out = String::with_capacity(body.len());
        let mut ranges = Vec::new();
        let mut rest = body;
        while let Some(at) = rest.find('@') {
            out.push_str(&rest[..at]);
            let after = &rest[at + 1..];
            let found = users.iter().find(|(user, _)| {
                after.starts_with(*user)
                    && !after[user.len()..]
                        .chars()
                        .next()
                        .is_some_and(char::is_alphanumeric)
            });
            let Some((user, jid)) = found else {
                out.push('@');
                rest = after;
                continue;
            };
            let start = out.len();
            out.push('@');
            match self.mention_name(jid) {
                Some(name) => out.push_str(name.trim()),
                None => out.push_str(user),
            }
            ranges.push((start, out.len(), self.mention_chat(jid)));
            rest = &after[user.len()..];
        }
        out.push_str(rest);
        (out, ranges)
    }

    /// The JIDs with no known pair: the senders of the open group, the
    /// mentioned LIDs, and the one-to-one chats. A LID asks for its phone
    /// JID, and a phone JID asks for its LID. Each JID comes one time. At
    /// most `limit` in one call.
    pub(super) fn take_phone_asks(&mut self, limit: usize) -> Vec<String> {
        // The open group first: the user looks at these rows.
        let senders = self.open_group_users().into_iter().map(|user| user.id);
        let mentioned: Vec<String> = senders
            .chain(
                self.chats
                    .values()
                    .flat_map(|record| &record.messages)
                    .flat_map(|message| self.mentions_of(message))
                    .filter(|jid| is_lid(jid)),
            )
            .chain(
                self.chats
                    .keys()
                    // Also a chat with a name: the other JID can have a
                    // second chat with the same person.
                    .filter(|jid| is_lid(jid) || jid.ends_with(PHONE_SERVER))
                    .cloned(),
            )
            .collect();
        let mut asks = Vec::new();
        for jid in mentioned {
            if asks.len() >= limit {
                break;
            }
            if self.alt_jid(&jid).is_none() && self.phone_asks.insert(jid.clone()) {
                asks.push(jid);
            }
        }
        asks
    }

    /// Phone JIDs found for mentioned LIDs. Returns the rows of the open
    /// chat that name one of them, so they show the name and number now.
    pub(super) fn apply_phones(&mut self, found: Vec<(String, String)>) -> Vec<AdapterEvent> {
        let mut changed = HashSet::new();
        let mut rows = Vec::new();
        for (lid, phone) in found {
            if self.learn_pair(&lid, &phone) {
                rows.extend(self.join_chats(&lid, &phone));
                changed.insert(lid);
            }
        }
        // A LID chat can show the name that the phone JID has now.
        rows.extend(self.person_rows(changed.iter().cloned().collect()));
        if !changed.is_empty() {
            rows.extend(self.open_rows_of(&changed));
        }
        rows
    }

    /// The person is not in the address book and has a name of their own
    /// choice. A person with no name shows the number already.
    fn is_unsaved(&self, jid: &str) -> bool {
        let saved = self.contact_name(jid).is_some()
            || [Some(jid), self.alt_jid(jid)]
                .into_iter()
                .flatten()
                .filter_map(|jid| self.chats.get(jid)?.name.as_ref())
                .any(|name| !name.trim().is_empty());
        !saved && self.person_name(jid).is_some()
    }

    /// One JID for each account: the LID when the inbox knows it. It stays the
    /// same when the phone number comes later.
    fn account_jid<'a>(&'a self, jid: &'a str) -> &'a str {
        self.lids.get(jid).map_or(jid, String::as_str)
    }

    /// What the inbox knows about the account of `jid`: one of its JIDs.
    pub(super) fn user(&self, jid: &str) -> KnownUser {
        let id = self.account_jid(jid);
        let other = self.alt_jid(id).map(str::to_owned);
        let phone = phone_label(id).or_else(|| other.as_deref().and_then(phone_label));
        KnownUser {
            id: id.to_owned(),
            name: self
                .person_name(jid)
                .unwrap_or_else(|| self.fallback_label(jid)),
            other,
            unsaved: self.is_unsaved(jid),
            phone,
        }
    }

    /// The accounts that send in the open group, each one time, newest first.
    /// Empty for a one-to-one chat.
    pub(super) fn open_group_users(&self) -> Vec<KnownUser> {
        let Some(record) = self
            .open
            .as_deref()
            .filter(|jid| is_group(jid))
            .and_then(|open| self.chats.get(open))
        else {
            return Vec::new();
        };
        let mut seen = HashSet::new();
        record
            .messages
            .iter()
            .rev()
            .filter(|row| !row.from_me)
            .map(WaMessage::sender)
            .filter(|jid| !is_group(jid) && seen.insert(self.account_jid(jid)))
            .map(|jid| self.user(jid))
            .collect()
    }

    /// The open group, when one of `lids` sends in it.
    pub(super) fn open_group_with(&self, lids: &[String]) -> Option<String> {
        self.open_group_users()
            .iter()
            .any(|user| lids.contains(&user.id))
            .then(|| self.open.clone())?
    }

    /// The rows of the open chat that name one of these people: as the
    /// sender, in a quote, or in a mention.
    fn open_rows_of(&self, jids: &HashSet<String>) -> Vec<AdapterEvent> {
        let Some(record) = self.open.as_deref().and_then(|open| self.chats.get(open)) else {
            return Vec::new();
        };
        let about = |jid: &str| {
            jids.contains(jid) || self.alt_jid(jid).is_some_and(|other| jids.contains(other))
        };
        record
            .messages
            .iter()
            .filter(|message| {
                (!message.from_me && about(message.sender()))
                    || message
                        .quote
                        .as_ref()
                        .and_then(|quote| quote.sender_jid.as_deref())
                        .is_some_and(about)
                    || self.mentions_of(message).iter().any(|jid| about(jid))
            })
            .map(|message| self.history_row(message))
            .collect()
    }

    fn chat_message(&self, message: &WaMessage, arrival: Arrival) -> ChatMessage {
        let failed = self
            .chats
            .get(&message.chat_jid)
            .is_some_and(|record| record.failed.contains(&message.id));
        let delivery = if failed {
            Delivery::Failed
        } else if message.id.starts_with(PENDING_PREFIX) {
            Delivery::Pending
        } else {
            Delivery::Sent
        };
        // A sticker with its image shows the image and no label. A photo
        // keeps its caption as the body.
        let picture = message.sticker.as_ref().and_then(|sticker| {
            match self
                .media
                .get(&(message.chat_jid.clone(), message.id.clone()))
            {
                Some(MediaState::Ready(bytes)) => Some(sticker.photo(bytes)),
                _ => None,
            }
        });
        let caption = message
            .sticker
            .as_ref()
            .is_some_and(|sticker| sticker.photo && message.body != PHOTO_LABEL);
        // A document with no caption has its name as the body, for the chat
        // list. The row shows the file, so the body is empty there.
        let named = message
            .document
            .as_ref()
            .is_some_and(|document| message.body == document.label());
        let body = if (picture.is_some() && !caption) || named {
            String::new()
        } else {
            message.body.clone()
        };
        // A video keeps its label or its caption, as a Telegram video does.
        // Its thumbnail is the photo of the row.
        let video = message
            .video
            .as_ref()
            .and_then(|video| video.clip(voice_file_id(&message.chat_jid, &message.id)))
            // A cached row from before the mark of a GIF has only its label.
            .map(|clip| {
                if message.body == GIF_LABEL {
                    clip.into_gif()
                } else {
                    clip
                }
            })
            .or_else(|| {
                message
                    .document
                    .as_ref()
                    .filter(|document| document.is_gif())?;
                let file_id = voice_file_id(&message.chat_jid, &message.id);
                MessageVideo::new(0, 0, 0, file_id, None).map(MessageVideo::into_gif)
            });
        let photo = picture.or_else(|| {
            video
                .as_ref()
                .and(message.video.as_ref())
                .and_then(Video::photo)
        });
        let (body, mentions) = self.with_mentions(&body, &self.mentions_of(message));
        let links = mention_links(&body, mentions);
        ChatMessage {
            protocol: ProtocolId::WhatsApp,
            conversation_id: conversation_id(&message.chat_jid),
            id: message.id.clone(),
            body,
            outbound: message.from_me,
            delivery,
            sent_at: message.timestamp,
            arrival,
            topic: None,
            links,
            photo,
            audio: message.voice.as_ref().and_then(|voice| {
                MessageAudio::new(
                    voice.seconds,
                    voice_file_id(&message.chat_jid, &message.id),
                    None,
                )
            }),
            video,
            file: message
                .document
                .as_ref()
                .map(|document| document.file(voice_file_id(&message.chat_jid, &message.id))),
            reactions: self.reaction_counts(&message.reactions),
            reply_quote: message.quote.as_ref().map(|quote| self.reply_quote(quote)),
            reply_to: message.reply_to.clone(),
            edited: false,
            keyboard: None,
            link_preview: message
                .link
                .as_ref()
                .map(Link::preview)
                .filter(|card| !card.is_empty()),
            sender_id: (!message.from_me).then(|| user_id(self.account_jid(message.sender()))),
            mentions_me: message.mentions_me,
        }
    }
}

fn moved_event(lid: &str, phone: &str) -> AdapterEvent {
    AdapterEvent::ConversationMoved {
        protocol: ProtocolId::WhatsApp,
        from: conversation_id(phone),
        to: conversation_id(lid),
    }
}

fn delivery_event(jid: &str, id: &str, delivery: Delivery) -> AdapterEvent {
    AdapterEvent::MessageDelivery {
        protocol: ProtocolId::WhatsApp,
        conversation_id: conversation_id(jid),
        message_id: id.to_string(),
        delivery,
    }
}

#[must_use]
pub(super) fn conversation_id(jid: &str) -> String {
    format!("{CONVERSATION_PREFIX}{jid}")
}

/// The id of an account, in the form of the id of its one-to-one chat.
#[must_use]
pub(super) fn user_id(jid: &str) -> UserId {
    UserId::new(conversation_id(jid))
}

/// The JID inside an id of [`user_id`].
#[must_use]
pub(super) fn user_jid(id: &UserId) -> &str {
    let id = id.as_str();
    id.strip_prefix(CONVERSATION_PREFIX).unwrap_or(id)
}

/// Chat JID from a conversation id. Placeholder and malformed ids return `None`.
#[must_use]
pub(super) fn parse_conversation_id(id: &str) -> Option<&str> {
    let jid = id.strip_prefix(CONVERSATION_PREFIX)?;
    let (user, server) = jid.split_once('@')?;
    if user.is_empty() || server.is_empty() || jid.chars().any(char::is_whitespace) {
        return None;
    }
    Some(jid)
}

/// Status stories, broadcast lists, and channels stay out of the inbox.
fn is_inbox_chat(jid: &str) -> bool {
    !jid.is_empty()
        && jid != STATUS_BROADCAST
        && !jid.ends_with(BROADCAST_SERVER)
        && !jid.ends_with(NEWSLETTER_SERVER)
}

pub(super) fn is_group(jid: &str) -> bool {
    jid.ends_with(GROUP_SERVER)
}

/// The server of a phone JID.
const PHONE_SERVER: &str = "@s.whatsapp.net";

/// The fewest digits of a user part that the body of an old row can mention.
/// A phone number or a LID is longer.
const MENTION_DIGITS_MIN: usize = 8;

/// Each "@" in `body` with a run of at least [`MENTION_DIGITS_MIN`] digits,
/// and no letter or digit after the run: the digits.
fn body_mentions(body: &str) -> Vec<&str> {
    let mut users = Vec::new();
    let mut rest = body;
    while let Some(at) = rest.find('@') {
        let after = &rest[at + 1..];
        let end = after
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(after.len());
        let user = &after[..end];
        let joined = after[end..]
            .chars()
            .next()
            .is_some_and(char::is_alphanumeric);
        if user.len() >= MENTION_DIGITS_MIN && !joined {
            users.push(user);
        }
        rest = &after[end..];
    }
    users
}

pub(super) fn is_lid(jid: &str) -> bool {
    jid.ends_with("@lid")
}

/// The user part of a JID, without the device: "123" for "123:4@lid".
fn jid_user(jid: &str) -> Option<&str> {
    let user = jid.split('@').next()?;
    let user = user.split(':').next()?;
    (!user.is_empty()).then_some(user)
}

fn fallback_label(jid: &str) -> String {
    if is_group(jid) {
        return "Unnamed group".into();
    }
    if let Some(phone) = phone_label(jid) {
        return phone;
    }
    // A LID has digits too, but it is no phone number. Its last digits keep
    // two such people apart.
    match jid_user(jid) {
        Some(user) if is_lid(jid) && user.chars().all(|ch| ch.is_ascii_digit()) => {
            format!("WhatsApp user {}", &user[user.len().saturating_sub(4)..])
        }
        _ => "Unknown contact".into(),
    }
}

/// The phone number of a phone JID as people write it: "+1 212-555-0142".
/// `None` for each other JID.
fn phone_label(jid: &str) -> Option<String> {
    if !jid.ends_with(PHONE_SERVER) {
        return None;
    }
    let user = jid_user(jid)?;
    if !user.chars().all(|ch| ch.is_ascii_digit()) {
        return None;
    }
    let plain = format!("+{user}");
    Some(
        phonenumber::parse(None, &plain)
            .ok()
            .filter(phonenumber::is_valid)
            .map_or(plain, |number| {
                number
                    .format()
                    .mode(phonenumber::Mode::International)
                    .to_string()
            }),
    )
}

/// Keep the push name of a sender. `true` when it is new for that person.
fn remember_name(names: &mut HashMap<String, String>, message: &WaMessage) -> bool {
    if message.from_me {
        return false;
    }
    let Some(name) = &message.sender_name else {
        return false;
    };
    let jid = message.sender();
    if is_group(jid) {
        return false;
    }
    let name = name.trim();
    if name.is_empty() {
        return false;
    }
    names.insert(jid.to_owned(), name.to_string()).as_deref() != Some(name)
}

/// Put `message` in its place by time. `true`: the cap dropped an older row,
/// so the cache does not start at the first message of the chat.
///
/// A chat with a fetched older page (`keeps_older`) keeps
/// [`FETCHED_MESSAGES_PER_CHAT`] rows, and the other chats keep
/// [`MESSAGES_PER_CHAT`]. The oldest rows go first: the phone has them.
fn insert_message(
    messages: &mut Vec<WaMessage>,
    keeps_older: bool,
    mut message: WaMessage,
) -> bool {
    if let Some(existing) = messages.iter_mut().find(|row| row.id == message.id) {
        // A refresh with no reactions keeps the reactions the cache counted.
        if message.reactions.is_empty() {
            message.reactions = std::mem::take(&mut existing.reactions);
        }
        *existing = message;
    } else {
        messages.push(message);
    }
    sort_and_trim(messages, keeps_older)
}

/// Sort the rows by time and drop the oldest ones over the cap. `true`: a
/// row was dropped.
fn sort_and_trim(messages: &mut Vec<WaMessage>, keeps_older: bool) -> bool {
    messages.sort_by(|a, b| a.timestamp.cmp(&b.timestamp).then_with(|| a.id.cmp(&b.id)));
    let cap = if keeps_older {
        FETCHED_MESSAGES_PER_CHAT
    } else {
        MESSAGES_PER_CHAT
    };
    let before = messages.len();
    let mut excess = before.saturating_sub(cap);
    if excess > 0 {
        messages.retain(|row| {
            if excess == 0 || row.id.starts_with(PENDING_PREFIX) {
                return true;
            }
            excess -= 1;
            false
        });
    }
    messages.len() < before
}

fn preview(body: &str) -> String {
    let line = body.lines().next().unwrap_or_default();
    let mut out: String = line.chars().take(PREVIEW_CHARS).collect();
    if line.chars().count() > PREVIEW_CHARS {
        out.push('…');
    }
    out
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    const GROUP: &str = "120363000000000009@g.us";
    const ANA_LID: &str = "223853863252019@lid";
    const ANA_PHONE: &str = "5511999990000@s.whatsapp.net";
    const BRUNO_LID: &str = "22385386325@lid";

    fn mention_message(id: &str, body: &str, mentions: &[&str]) -> WaMessage {
        WaMessage {
            lost_media: false,
            sender_jid: Some("99@lid".into()),
            mentions: mentions.iter().map(|jid| (*jid).to_string()).collect(),
            ..message(GROUP, id, body, 10)
        }
    }

    /// #503: a live mention of this account goes to the shell with its mark.
    #[test]
    fn a_live_mention_of_this_account_has_its_mark() {
        let mut inbox = Inbox::default();
        let plain = message(GROUP, "m1", "hi", 10);
        let mention = WaMessage {
            mentions_me: true,
            ..message(GROUP, "m2", "hi", 11)
        };
        let marks: Vec<bool> = rows_of(&inbox.apply_messages(vec![plain, mention]))
            .iter()
            .map(|row| row.mentions_me)
            .collect();
        assert_eq!(marks, [false, true]);
    }

    fn rows_of(events: &[AdapterEvent]) -> Vec<ChatMessage> {
        events
            .iter()
            .filter_map(|event| match event {
                AdapterEvent::MessageReceived { message } => Some(message.clone()),
                _ => None,
            })
            .collect()
    }

    fn sender_name(inbox: &Inbox, message: &ChatMessage) -> String {
        let id = message.sender_id.as_ref().expect("another person");
        inbox.user(user_jid(id)).name
    }

    /// A known name replaces the user part. The range covers "@" and the
    /// name. A mention with no known name keeps its text and its range.
    /// A group sender with no address-book name has the mark and the phone
    /// number. A LID with no known phone never shows as a phone number.
    #[test]
    fn an_unsaved_group_sender_has_the_mark_and_the_phone() {
        const GROUP: &str = "120363000000000010@g.us";
        const PHONE: &str = "12125550142@s.whatsapp.net";
        let mut inbox = Inbox::default();
        let _ = inbox.view(Some(GROUP));
        let mut row = message(GROUP, "m1", "hola", 5);
        row.sender_jid = Some(ANA_LID.into());
        row.sender_name = None;
        let events = inbox.apply_messages(vec![row.clone()]);
        let shown = received_id(&events, "m1").expect("a row");
        assert_eq!(sender_name(&inbox, &shown), "WhatsApp user 2019");
        assert_eq!(shown.sender_id, Some(user_id(ANA_LID)));
        assert!(!inbox.open_group_users()[0].unsaved, "no name to mark");

        // The push name comes with a later message. The old row has it too.
        row.id = "m2".into();
        row.sender_name = Some("Lena".into());
        let events = inbox.apply_messages(vec![row]);
        for id in ["m1", "m2"] {
            let shown = received_id(&events, id).expect("a row");
            assert_eq!(sender_name(&inbox, &shown), "Lena");
        }

        let user = inbox.open_group_users().remove(0);
        assert!(user.unsaved && user.phone.is_none());

        // The senders of the open group ask for their phone JID.
        assert_eq!(inbox.take_phone_asks(10), vec![ANA_LID.to_string()]);
        let _ = inbox.apply_phones(vec![(ANA_LID.into(), PHONE.into())]);
        // The id stays the LID, also for a message with the phone JID.
        let mut late = message(GROUP, "m3", "hola", 6);
        late.sender_jid = Some(PHONE.into());
        let events = inbox.apply_messages(vec![late]);
        let shown = received_id(&events, "m3").expect("a row");
        assert_eq!(shown.sender_id, Some(user_id(ANA_LID)));
        let users = inbox.open_group_users();
        assert_eq!(users.len(), 1, "one person");
        assert_eq!(users[0].phone.as_deref(), Some("+1 212-555-0142"));
        assert!(users[0].unsaved);

        // A saved contact has no mark.
        let events = inbox.apply_contacts(vec![WaContact {
            jid: PHONE.into(),
            name: Some("Lena Example".into()),
            lid: None,
            phone: None,
        }]);
        let shown = received_id(&events, "m1").expect("the row comes again");
        assert_eq!(sender_name(&inbox, &shown), "Lena Example");
        assert!(!inbox.open_group_users()[0].unsaved);
    }

    #[test]
    fn a_mention_shows_the_name_of_the_person() {
        let mut inbox = Inbox::default();
        inbox.names.insert(ANA_LID.into(), "Ana".into());
        let events = inbox.apply_messages(vec![mention_message(
            "m1",
            "@223853863252019 hi @22385386325 and @7",
            &[ANA_LID, BRUNO_LID],
        )]);
        let rows = rows_of(&events);
        assert_eq!(rows[0].body, "@Ana hi @22385386325 and @7");
        let ranges: Vec<(usize, usize, bool)> = rows[0]
            .links
            .iter()
            .map(|link| (link.start, link.end, link.is_mention()))
            .collect();
        assert_eq!(ranges, vec![(0, 4, true), (8, 20, true)]);
        assert_eq!(rows[0].links[0].chat(), None, "no one-to-one chat yet");
    }

    /// "@123" does not take the start of "@1234", and a longer number after
    /// the user part is not a mention.
    #[test]
    fn a_mention_matches_the_whole_user_part() {
        let mut inbox = Inbox::default();
        inbox.names.insert("123@lid".into(), "Short".into());
        inbox.names.insert("1234@lid".into(), "Long".into());
        let (body, ranges) =
            inbox.with_mentions("@1234 @123 @12345", &["123@lid".into(), "1234@lid".into()]);
        assert_eq!(body, "@Long @Short @12345");
        assert_eq!(ranges.len(), 2);
    }

    /// The phone JID of a LID gives the contact name and the chat. The open
    /// chat gets its row again, and the preview shows the name.
    #[test]
    fn a_phone_for_a_lid_names_the_mention_and_opens_the_chat() {
        let mut inbox = Inbox::default();
        let _ = inbox.apply_history(
            vec![HistoryChat {
                jid: ANA_PHONE.into(),
                name: Some("Ana Contact".into()),
                unread: 0,
                timestamp: 5,
                messages: vec![message(ANA_PHONE, "d1", "oi", 5)],
                mute: Mute::Off,
            }],
            Vec::new(),
        );
        let _ = inbox.apply_messages(vec![mention_message(
            "m1",
            "@223853863252019 hi",
            &[ANA_LID],
        )]);
        let _ = inbox.open_chat(GROUP);
        // The sender of the open group asks first, then the mention, then
        // the phone chat, for its LID.
        assert_eq!(
            inbox.take_phone_asks(10),
            vec![
                "99@lid".to_string(),
                ANA_LID.to_string(),
                ANA_PHONE.to_string()
            ]
        );
        assert!(inbox.take_phone_asks(10).is_empty(), "one ask for each LID");
        let rows = rows_of(&inbox.apply_phones(vec![(ANA_LID.into(), ANA_PHONE.into())]));
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].body, "@Ana Contact hi");
        assert_eq!(
            rows[0].links[0].chat(),
            Some(conversation_id(ANA_LID).as_str())
        );
        let Some(AdapterEvent::ConversationUpsert { conversation }) = inbox.upsert_event(GROUP)
        else {
            panic!("group row");
        };
        assert_eq!(conversation.preview, "@Ana Contact hi");
        // A value that is not a phone JID is not kept.
        let rows = inbox.apply_phones(vec![(BRUNO_LID.into(), "x@g.us".into())]);
        assert!(rows.is_empty());
        inbox.new_connection();
        assert_eq!(
            inbox.take_phone_asks(10),
            vec!["99@lid".to_string()],
            "the known LID is not asked again"
        );
    }

    /// A row saved before mentions were kept has no mention list. Its
    /// body still shows the name, also as the quote of a reply: a known
    /// phone number names the person now, and a LID asks the device store.
    /// An unknown LID and a short number keep their text.
    #[test]
    fn a_row_with_no_mention_list_still_shows_the_name() {
        let mut inbox = Inbox::default();
        let _ = inbox.apply_history(
            vec![HistoryChat {
                jid: ANA_PHONE.into(),
                name: Some("Ana Contact".into()),
                unread: 0,
                timestamp: 5,
                messages: vec![message(ANA_PHONE, "d1", "oi", 5)],
                mute: Mute::Off,
            }],
            Vec::new(),
        );
        let events = inbox.apply_messages(vec![
            mention_message(
                "m1",
                "@5511999990000 e @223853863252019 e @190838382571528?",
                &[],
            ),
            mention_message("m2", "@123 and a@22385386325x", &[]),
        ]);
        let rows = rows_of(&events);
        assert_eq!(
            rows[0].body,
            "@Ana Contact e @223853863252019 e @190838382571528?"
        );
        assert_eq!(rows[1].body, "@123 and a@22385386325x");
        let _ = inbox.open_chat(GROUP);
        let mut asks = inbox.take_phone_asks(10);
        asks.sort();
        assert_eq!(
            asks,
            vec![
                "190838382571528@lid".to_string(),
                ANA_LID.to_string(),
                ANA_PHONE.to_string(),
                "99@lid".to_string(),
            ]
        );
        let rows = rows_of(&inbox.apply_phones(vec![(ANA_LID.into(), ANA_PHONE.into())]));
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].body,
            "@Ana Contact e @Ana Contact e @190838382571528?"
        );
    }

    /// The cache search (#536) finds the cached messages, in one chat or
    /// in every chat, newest first and with the sender of the row. A
    /// message older than the loaded page of its chat still answers.
    #[test]
    fn a_search_finds_the_cached_messages() {
        let mut inbox = Inbox::default();
        let _ = inbox.apply_messages(vec![
            message(ANA_PHONE, "a1", "Tea at five?", 100),
            message(ANA_PHONE, "a2", "coffee", 200),
            message(GROUP, "g1", "more TEA please", 300),
        ]);
        let all = inbox.search(None, "tea");
        let ids: Vec<&str> = all.iter().map(|hit| hit.message_id.as_str()).collect();
        assert_eq!(ids, ["g1", "a1"], "newest first");
        assert_eq!(all[0].sender_id, Some(user_id(GROUP)));
        assert_eq!(all[0].conversation_id, conversation_id(GROUP));
        assert!(all[0].text.contains("TEA"), "{}", all[0].text);
        let one = inbox.search(Some(ANA_PHONE), "TEA");
        assert_eq!(one.len(), 1);
        assert_eq!(one[0].message_id, "a1");
        assert!(inbox.search(None, "zzz").is_empty());
        assert!(inbox.search(None, "  ").is_empty(), "empty text");
        assert!(
            inbox
                .search(Some("nobody@s.whatsapp.net"), "tea")
                .is_empty()
        );
        // A mention searches by the name it shows, not by its JID.
        let _ = inbox.apply_contacts(vec![WaContact {
            jid: ANA_PHONE.into(),
            name: Some("Ana Contact".into()),
            lid: None,
            phone: None,
        }]);
        let _ = inbox.apply_messages(vec![mention_message(
            "m9",
            "@223853863252019 hi",
            &[ANA_LID],
        )]);
        let _ = inbox.apply_phones(vec![(ANA_LID.into(), ANA_PHONE.into())]);
        // The chat has the LID now. The older phone JID still names it.
        let moved = inbox.search(Some(ANA_PHONE), "five");
        assert_eq!(moved.len(), 1);
        assert_eq!(moved[0].conversation_id, conversation_id(ANA_LID));
        assert_eq!(moved[0].sender_id, Some(user_id(ANA_LID)));
        let named = inbox.search(None, "Ana Contact");
        let named_ids: Vec<&str> = named.iter().map(|hit| hit.message_id.as_str()).collect();
        assert_eq!(named_ids, ["m9"]);
        assert!(named[0].text.contains("Ana Contact"), "{}", named[0].text);
        // A document with no caption searches by its file name, and the
        // snippet keeps the name: its row clears that body.
        let mut document = message(ANA_PHONE, "d9", "report-final.pdf", 400);
        document.document = Some(Document {
            name: "report-final.pdf".into(),
            mime: "application/pdf".into(),
            size: 12,
            media: None,
        });
        let _ = inbox.apply_messages(vec![document]);
        let filed = inbox.search(None, "final");
        assert_eq!(filed.len(), 1);
        assert_eq!(filed[0].message_id, "d9");
        assert_eq!(filed[0].text, "report-final.pdf");
    }

    /// The mentions stay in the disk cache. A row saved before mentions
    /// loads with none.
    #[test]
    fn the_mentions_of_a_message_survive_the_disk_cache() {
        let mut inbox = Inbox::default();
        let _ = inbox.apply_messages(vec![mention_message("m1", "@223853863252019", &[ANA_LID])]);
        let changes = inbox.changes(&SavedHashes::default());
        let (jid, _, chat) = changes.chats[0].clone();
        let mut restored = Inbox::default();
        let _ = restored.restore(SavedInbox {
            chats: vec![(jid, chat.clone())],
            ..SavedInbox::default()
        });
        assert_eq!(restored.take_phone_asks(10), vec![ANA_LID.to_string()]);
        let mut old: serde_json::Value = serde_json::to_value(&chat).expect("encode");
        old["messages"][0]
            .as_object_mut()
            .expect("message")
            .remove("mentions");
        let back: SavedChat = serde_json::from_value(old).expect("an old row loads");
        assert!(back.messages[0].mentions.is_empty());
    }

    /// A cache file of an older build has no reactions and no replies. It
    /// still reads. Each person counts once, and a new emoji of the same
    /// person takes the place of the old one.
    #[test]
    fn reactions_count_each_person_once_and_old_saves_still_read() {
        let old = r#"{"id":"a","from_me":false,"sender_name":null,"sender_jid":null,"body":"hi","timestamp":1}"#;
        let saved: SavedMessage = serde_json::from_str(old).expect("old line");
        assert!(saved.reactions.is_empty() && saved.reply_to.is_none());

        let mut reactions = Vec::new();
        set_reaction(&mut reactions, "b@s.whatsapp.net", "👍");
        set_reaction(&mut reactions, ME, "👍");
        set_reaction(&mut reactions, "c@s.whatsapp.net", "❤️");
        set_reaction(&mut reactions, "c@s.whatsapp.net", "👍");
        let name = |jid: &str| jid.split('@').next().unwrap_or_default().to_owned();
        let counts = reaction_counts(&reactions, name);
        assert_eq!(counts.len(), 1);
        assert_eq!((counts[0].count, counts[0].mine), (3, true));
        assert_eq!(counts[0].names, vec!["b", "c"], "this account is mine");
        set_reaction(&mut reactions, ME, "");
        assert_eq!(
            reaction_counts(&reactions, name)[0].count,
            2,
            "an empty emoji removes"
        );
    }

    pub(in crate::whatsapp) fn message(chat: &str, id: &str, body: &str, ts: i64) -> WaMessage {
        WaMessage {
            lost_media: false,
            chat_jid: chat.into(),
            id: id.into(),
            from_me: false,
            sender_name: Some("Ana".into()),
            sender_jid: Some(chat.into()),
            sender_alt: None,
            body: body.into(),
            timestamp: ts,
            sticker: None,
            voice: None,
            video: None,
            document: None,
            reactions: Vec::new(),
            quote: None,
            reply_to: None,
            mentions: Vec::new(),
            link: None,
            mentions_me: false,
        }
    }

    pub(in crate::whatsapp) fn sticker_message(chat: &str, id: &str, ts: i64) -> WaMessage {
        WaMessage {
            lost_media: false,
            sticker: Some(Sticker {
                width: 512,
                height: 256,
                media: MediaRef::fake(MediaClass::Sticker, id),
                photo: false,
            }),
            ..message(chat, id, "[sticker]", ts)
        }
    }

    fn received_id(events: &[AdapterEvent], id: &str) -> Option<ChatMessage> {
        events.iter().find_map(|event| match event {
            AdapterEvent::MessageReceived { message } if message.id == id => Some(message.clone()),
            _ => None,
        })
    }

    /// A 1x1 PNG.
    pub(in crate::whatsapp) const PIXEL_PNG: [u8; 67] = [
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00,
        0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49,
        0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];

    fn photo_message(chat: &str, id: &str, body: &str) -> WaMessage {
        WaMessage {
            lost_media: false,
            sticker: Some(Sticker {
                width: 0,
                height: 0,
                media: MediaRef::fake(MediaClass::Image, id),
                photo: true,
            }),
            ..message(chat, id, body, 1)
        }
    }

    /// A photo row shows its label or its caption first. With its image, a
    /// caption stays the body, the label goes, and the photo has the size of
    /// its image.
    #[test]
    fn a_photo_keeps_its_caption_and_drops_its_label() {
        let chat = "15550111@s.whatsapp.net";
        let mut inbox = Inbox::default();
        let events = inbox.apply_messages(vec![
            photo_message(chat, "p1", "[photo]"),
            photo_message(chat, "p2", "at the lake"),
        ]);
        assert_eq!(inbox.media_requests(&events, true).len(), 2);
        for (id, body) in [("p1", ""), ("p2", "at the lake")] {
            let event = inbox
                .finish_media(chat, id, Some(PIXEL_PNG.to_vec()))
                .expect("the row again");
            let AdapterEvent::MessageReceived { message } = event else {
                panic!("not a message row: {event:?}");
            };
            assert_eq!(message.body, body, "{id}");
            let photo = message.photo.expect("photo");
            assert_eq!((photo.width, photo.height), (1, 1), "{id}");
        }
    }

    /// A sticker row shows "[sticker]" first and asks for its image one
    /// time. With the image, the row comes again with the photo and no label.
    /// The chat list keeps "[sticker]" as the preview.
    #[test]
    fn a_sticker_shows_its_image_after_the_download() {
        let mut inbox = Inbox::default();
        let chat = "111@s.whatsapp.net";
        let events = inbox.apply_messages(vec![sticker_message(chat, "s1", 1)]);
        let row = received_id(&events, "s1").expect("sticker row");
        assert_eq!(row.body, "[sticker]");
        assert!(row.photo.is_none());
        let requests = inbox.media_requests(&events, true);
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].id, "s1");
        assert!(
            inbox.media_requests(&events, true).is_empty(),
            "a running download does not ask again"
        );

        let event = inbox
            .finish_media(chat, "s1", Some(vec![1, 2, 3]))
            .expect("the row again");
        let AdapterEvent::MessageReceived { message } = event else {
            panic!("not a message row: {event:?}");
        };
        assert_eq!(message.body, "");
        assert_eq!(message.arrival, Arrival::History);
        let photo = message.photo.expect("photo");
        assert_eq!((photo.width, photo.height), (160, 80));
        assert_eq!(
            photo.sizes[0].bytes.as_ref().map(ImageBytes::as_slice),
            Some([1, 2, 3].as_slice())
        );
        // An open of the chat sends the image with the row.
        let opened = inbox.open_chat(chat).expect("open");
        assert!(received_id(&opened, "s1").expect("row").photo.is_some());
        assert!(inbox.media_requests(&opened, true).is_empty());
        let preview = upserts(&opened)[0].preview.clone();
        assert_eq!(preview, "[sticker]");
    }

    pub(in crate::whatsapp) fn video_message(chat: &str, id: &str, note: bool) -> WaMessage {
        WaMessage {
            lost_media: false,
            video: Some(Video {
                seconds: 12,
                width: 640,
                height: 360,
                media: MediaRef::fake(MediaClass::Video, id),
                note,
                gif: false,
                thumbnail: Some(PIXEL_PNG.to_vec()),
            }),
            ..message(chat, id, "[video]", 4)
        }
    }

    /// A GIF has its own mark, with a caption too. A row that the cache kept
    /// from before that mark has only the label.
    #[test]
    fn a_gif_row_is_a_gif_also_from_an_older_cache() {
        let chat = "111@s.whatsapp.net";
        let mut inbox = Inbox::default();
        let mut captioned = video_message(chat, "g1", false);
        captioned.body = "look".into();
        if let Some(video) = captioned.video.as_mut() {
            video.gif = true;
        }
        let mut older = video_message(chat, "g2", false);
        older.body = GIF_LABEL.into();
        let events = inbox.apply_messages(vec![captioned, older]);
        for id in ["g1", "g2"] {
            let row = received_id(&events, id).expect("row");
            assert!(row.video.expect("clip").is_gif(), "{id}");
        }
    }

    /// A video row has a handle, its length, its size, and its thumbnail as
    /// the photo. It keeps its label. A round video message is a note. A
    /// thumbnail that is not an image gives no photo, and the video stays.
    #[test]
    fn a_video_row_has_a_handle_and_its_thumbnail() {
        let chat = "111@s.whatsapp.net";
        let mut inbox = Inbox::default();
        let mut bad = video_message(chat, "v3", false);
        if let Some(video) = bad.video.as_mut() {
            video.thumbnail = Some(b"not an image".to_vec());
            video.seconds = 0;
        }
        let events = inbox.apply_messages(vec![
            video_message(chat, "v1", false),
            video_message(chat, "v2", true),
            bad,
        ]);
        let row = received_id(&events, "v1").expect("video row");
        assert_eq!(row.body, "[video]");
        let video = row.video.expect("video");
        assert_eq!(video.duration_secs(), 12);
        assert_eq!(video.size(), (640, 360));
        assert_eq!(video.file_id(), voice_file_id(chat, "v1"));
        assert!(!video.is_note() && !video.is_gif());
        assert!(video.file().is_none());
        let photo = row.photo.expect("the thumbnail");
        assert_eq!((photo.width, photo.height), (640, 360));
        assert_eq!(
            photo.sizes[0].bytes.as_ref().map(ImageBytes::as_slice),
            Some(PIXEL_PNG.as_slice())
        );
        assert!(
            received_id(&events, "v2")
                .and_then(|row| row.video)
                .expect("note")
                .is_note()
        );
        let plain = received_id(&events, "v3").expect("row");
        assert!(plain.photo.is_none());
        assert!(plain.video.is_some());
        // A video is not a sticker: nothing downloads before Play.
        assert!(inbox.media_requests(&events, true).is_empty());
        assert!(inbox.video_media(video.file_id()).is_some());
        assert!(inbox.voice_media(video.file_id()).is_none());
        assert!(
            inbox
                .video_media(video.file_id().wrapping_add(1).max(1))
                .is_none()
        );
        let debug = format!("{:?}", video_message(chat, "v1", false).video);
        assert!(!debug.contains("/fake/"), "{debug}");
    }

    pub(in crate::whatsapp) fn document_message(chat: &str, id: &str, body: &str) -> WaMessage {
        WaMessage {
            lost_media: false,
            document: Some(Document {
                name: "notes.pdf".into(),
                mime: "application/pdf".into(),
                size: 2048,
                media: Some(MediaRef::fake(MediaClass::Document, id)),
            }),
            ..message(chat, id, body, 5)
        }
    }

    /// A document row has the file: its name, its type, its size, and a
    /// handle. With no caption, the name is the preview of the chat list
    /// and the row has no body. A caption stays the body. A document with
    /// no reference has no handle. The reference survives the disk cache.
    #[test]
    fn a_document_row_has_its_file() {
        let chat = "15550113@s.whatsapp.net";
        let mut inbox = Inbox::default();
        let mut large = document_message(chat, "d3", "notes.pdf");
        if let Some(document) = large.document.as_mut() {
            document.media = None;
        }
        let events = inbox.apply_messages(vec![
            document_message(chat, "d1", "notes.pdf"),
            document_message(chat, "d2", "read this"),
            large,
        ]);
        let row = received_id(&events, "d1").expect("row");
        assert_eq!(row.body, "");
        let file = row.file.expect("file");
        assert_eq!(file.name(), "notes.pdf");
        assert_eq!(file.mime(), "application/pdf");
        assert_eq!(file.size(), 2048);
        assert_eq!(file.file_id(), voice_file_id(chat, "d1"));
        assert!(file.file().is_none());
        assert_eq!(received_id(&events, "d2").expect("row").body, "read this");
        let no_handle = received_id(&events, "d3").and_then(|row| row.file);
        assert_eq!(no_handle.expect("file").file_id(), 0);
        assert!(inbox.media_requests(&events, true).is_empty());
        let (media, name) = inbox.document_media(file.file_id()).expect("reference");
        assert_eq!(media.class, MediaClass::Document);
        assert_eq!(name, "notes.pdf");
        assert!(inbox.document_media(voice_file_id(chat, "d3")).is_none());
        assert!(inbox.video_media(file.file_id()).is_none());
        let debug = format!("{:?}", document_message(chat, "d1", "x").document);
        assert!(!debug.contains("notes"), "{debug}");

        let changes = inbox.changes(&SavedHashes::default());
        let (_, _, saved) = &changes.chats[0];
        let json = serde_json::to_string(saved).expect("json");
        let loaded: SavedChat = serde_json::from_str(&json).expect("reads back");
        let mut restored = Inbox::default();
        let _ = restored.restore(SavedInbox {
            chats: vec![(chat.to_string(), loaded)],
            ..SavedInbox::default()
        });
        let opened = restored.open_chat(chat).expect("open");
        assert!(received_id(&opened, "d1").expect("row").file.is_some());
        assert!(restored.document_media(file.file_id()).is_some());
    }

    /// A `.gif` file plays in its row, and the line of the file stays.
    #[test]
    fn a_gif_document_plays_and_keeps_its_file() {
        let chat = "15550114@s.whatsapp.net";
        let mut inbox = Inbox::default();
        let mut gif = document_message(chat, "d1", "cat.gif");
        if let Some(document) = gif.document.as_mut() {
            document.name = "cat.gif".into();
            document.mime = "image/gif".into();
        }
        let mut large = gif.clone();
        large.id = "d2".into();
        if let Some(document) = large.document.as_mut() {
            document.media = None;
        }
        let events = inbox.apply_messages(vec![gif, large]);
        let row = received_id(&events, "d1").expect("row");
        let video = row.video.expect("a GIF");
        assert!(video.is_gif() && row.file.is_some());
        let media = inbox.video_media(video.file_id()).expect("reference");
        assert_eq!(media.class, MediaClass::Document);
        let large = received_id(&events, "d2").expect("row");
        assert!(large.video.is_none() && large.file.is_some());
    }

    /// An own photo that comes from another device is a live row, and it
    /// asks for its image as the photo of another person does.
    #[test]
    fn an_own_photo_of_another_device_asks_for_its_image() {
        let chat = "15550115@s.whatsapp.net";
        let mut inbox = Inbox::default();
        let mut own = photo_message(chat, "own-1", PHOTO_LABEL);
        own.from_me = true;
        let events = inbox.apply_messages(vec![own]);
        let requests = inbox.media_requests(&events, false);
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].id, "own-1");
    }

    /// The row of a photo send gets the download reference of its file. It
    /// then asks for its image as a photo of another device does, and the
    /// row shows the photo with no label.
    #[test]
    fn a_sent_photo_row_gets_its_photo() {
        let chat = "15550114@s.whatsapp.net";
        let mut inbox = Inbox::default();
        let (pending, _, _) = inbox.begin_send(chat, PHOTO_LABEL, 9);
        inbox.set_sent_media(
            chat,
            &pending,
            photo_message(chat, "x", PHOTO_LABEL).sticker,
            None,
        );
        let events = inbox.confirm_send(chat, &pending, "SRV1".into());
        let requests = inbox.media_requests(&events, true);
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].id, "SRV1");
        let event = inbox
            .finish_media(chat, "SRV1", Some(PIXEL_PNG.to_vec()))
            .expect("the row again");
        let AdapterEvent::MessageReceived { message } = event else {
            panic!("not a message row: {event:?}");
        };
        assert!(message.outbound);
        assert_eq!(message.body, "");
        assert!(message.photo.is_some());
        // The chat cache keeps the reference.
        let changes = inbox.changes(&SavedHashes::default());
        let (_, _, saved) = &changes.chats[0];
        assert!(saved.messages.iter().any(|row| row.sticker.is_some()));
    }

    /// The chat cache keeps the media references. After a restart, a
    /// sticker row asks for its image again, and a voice note and a video
    /// keep their handles. A row of an older cache, with no reference,
    /// still reads.
    #[test]
    fn the_media_of_a_message_survives_the_disk_cache() {
        let chat = "111@s.whatsapp.net";
        let mut inbox = Inbox::default();
        let voice = WaMessage {
            lost_media: false,
            voice: Some(Voice {
                seconds: 7,
                media: MediaRef::fake(MediaClass::Audio, "a1"),
            }),
            ..message(chat, "a1", "[voice message]", 2)
        };
        let _ = inbox.apply_messages(vec![
            sticker_message(chat, "s1", 1),
            voice,
            video_message(chat, "v1", true),
        ]);
        let changes = inbox.changes(&SavedHashes::default());
        let (_, _, saved) = &changes.chats[0];
        let json = serde_json::to_string(saved).expect("json");
        assert!(json.contains("\"media_key\":\"AQEB"), "one base64 string");
        let loaded: SavedChat = serde_json::from_str(&json).expect("reads back");
        assert_eq!(&loaded, saved);

        let mut restored = Inbox::default();
        let hashes = restored.restore(SavedInbox {
            chats: vec![(chat.to_string(), loaded)],
            ..SavedInbox::default()
        });
        assert!(restored.changes(&hashes).is_empty(), "restored = saved");
        let opened = restored.open_chat(chat).expect("open");
        let requests = restored.media_requests(&opened, true);
        assert_eq!(requests.len(), 1, "the sticker asks for its image");
        assert_eq!(requests[0].id, "s1");
        assert_eq!(requests[0].media.class, MediaClass::Sticker);
        let audio = received_id(&opened, "a1").and_then(|row| row.audio);
        assert_eq!(audio.expect("audio").file_id(), voice_file_id(chat, "a1"));
        let video = received_id(&opened, "v1").and_then(|row| row.video);
        let video = video.expect("video");
        assert!(video.is_note());
        assert!(restored.video_media(video.file_id()).is_some());
        assert!(received_id(&opened, "v1").expect("row").photo.is_some());

        let old = r#"{"id":"m1","from_me":false,"sender_name":null,"sender_jid":null,"body":"[sticker]","timestamp":1}"#;
        let old: SavedMessage = serde_json::from_str(old).expect("an older row");
        assert!(old.sticker.is_none() && old.voice.is_none() && old.video.is_none());
    }

    /// A failed or too large download keeps the label. It asks again when
    /// the chat opens again, a few times at most. A live row does not ask
    /// again. A text message never asks.
    #[test]
    fn a_failed_sticker_download_keeps_the_label() {
        let mut inbox = Inbox::default();
        let chat = "111@s.whatsapp.net";
        let events = inbox.apply_messages(vec![
            sticker_message(chat, "s1", 1),
            sticker_message(chat, "s2", 2),
            message(chat, "t1", "hi", 3),
        ]);
        let requests = inbox.media_requests(&events, true);
        assert_eq!(requests.len(), 2);
        assert_eq!(inbox.finish_media(chat, "s1", None), None);
        assert_eq!(
            inbox.finish_media(chat, "s2", Some(vec![0; MEDIA_MAX_BYTES + 1])),
            None
        );
        let opened = inbox.open_chat(chat).expect("open");
        assert_eq!(received_id(&opened, "s1").expect("row").body, "[sticker]");
        assert!(
            inbox.media_requests(&opened, false).is_empty(),
            "only an open chat asks again"
        );
        for _ in 1..MEDIA_TRIES {
            let again = inbox.media_requests(&opened, true);
            assert_eq!(again.len(), 2, "an open chat asks again");
            assert!(inbox.media_requests(&opened, true).is_empty(), "it runs");
            assert_eq!(inbox.finish_media(chat, "s1", None), None);
            assert_eq!(inbox.finish_media(chat, "s2", None), None);
        }
        assert!(
            inbox.media_requests(&opened, true).is_empty(),
            "the last try failed: no more downloads in this run"
        );
        // A result after a reset is dropped.
        inbox.clear();
        assert_eq!(inbox.finish_media(chat, "s1", Some(vec![1])), None);
    }

    #[test]
    fn the_sticker_limit_is_the_wire_limit() {
        assert_eq!(MEDIA_MAX_BYTES, thinwire_ipc::WirePhoto::MAX_BYTES);
    }

    #[test]
    fn a_sticker_keeps_its_shape_at_the_thread_size() {
        assert_eq!(sticker_side(512, 512), (160, 160));
        assert_eq!(sticker_side(256, 512), (80, 160));
        assert_eq!(sticker_side(0, 0), (160, 160));
        assert_eq!(sticker_side(1, 4000), (1, 160));
    }

    fn upserts(events: &[AdapterEvent]) -> Vec<&Conversation> {
        events
            .iter()
            .filter_map(|event| match event {
                AdapterEvent::ConversationUpsert { conversation } => Some(conversation),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn mute_values_follow_whatsapp_app_state() {
        let now = 1_800_000_000_000;
        assert_eq!(Mute::from_action(Some(false), Some(-1)), Mute::Off);
        assert_eq!(
            Mute::from_action(Some(true), Some(0)),
            Mute::Off,
            "0 is unmuted"
        );
        assert_eq!(Mute::from_action(Some(true), Some(-1)), Mute::Forever);
        assert_eq!(Mute::from_action(Some(true), None), Mute::Forever);
        assert_eq!(
            Mute::from_action(Some(true), Some(now + 60_000)),
            Mute::UntilMs(now + 60_000)
        );
        assert_eq!(Mute::from_history(None), Mute::Off);
        assert_eq!(Mute::from_history(Some(0)), Mute::Off);
        assert_eq!(Mute::from_history(Some(u64::MAX)), Mute::Forever);
        // A small value is in seconds.
        assert_eq!(
            Mute::from_history(Some(1_800_000_060)),
            Mute::UntilMs(1_800_000_060_000)
        );
        assert!(Mute::Forever.is_on(now));
        assert!(Mute::UntilMs(now + 1).is_on(now));
        assert!(!Mute::UntilMs(now).is_on(now), "the mute ended");
        assert!(!Mute::Off.is_on(now));
    }

    #[test]
    fn a_chat_muted_on_the_phone_is_a_muted_row() {
        const CHAT: &str = "111@s.whatsapp.net";
        let mut inbox = Inbox::default();
        let rows = inbox.apply_history(
            vec![HistoryChat {
                mute: Mute::Forever,
                jid: CHAT.into(),
                name: None,
                unread: 0,
                timestamp: 10,
                messages: vec![message(CHAT, "a", "hi", 10)],
            }],
            Vec::new(),
        );
        assert!(upserts(&rows)[0].muted, "from the history sync");

        // The phone unmutes it: a live change.
        let row = inbox.apply_mute(CHAT, Mute::Off).expect("row");
        assert!(!upserts(&[row])[0].muted, "unmuted");
        // An older history chunk does not mute it again.
        let rows = inbox.apply_history(
            vec![HistoryChat {
                mute: Mute::Forever,
                jid: CHAT.into(),
                name: None,
                unread: 0,
                timestamp: 5,
                messages: Vec::new(),
            }],
            Vec::new(),
        );
        assert!(!upserts(&rows)[0].muted, "the live change wins");

        // A mute that ended by its time: the row comes before the message.
        inbox.apply_mute(CHAT, Mute::UntilMs(1));
        let events = inbox.apply_messages(vec![message(CHAT, "b", "back", 20)]);
        let first_row = events
            .iter()
            .position(|event| matches!(event, AdapterEvent::ConversationUpsert { .. }))
            .expect("row");
        let the_message = events
            .iter()
            .position(|event| matches!(event, AdapterEvent::MessageReceived { .. }))
            .expect("message");
        assert!(first_row < the_message);
        assert!(!upserts(&events)[0].muted);
    }

    /// Unread messages of the rows that are not muted: the shell's window
    /// title count (`Snapshot::unread_total`).
    fn title_count(rows: &[&Conversation]) -> u32 {
        rows.iter()
            .filter(|row| !row.muted)
            .map(|row| row.unread)
            .sum()
    }

    fn mute_chunk(jid: &str, mute: Mute) -> Vec<HistoryChat> {
        vec![HistoryChat {
            jid: jid.into(),
            name: None,
            unread: 0,
            timestamp: 10,
            messages: Vec::new(),
            mute,
        }]
    }

    /// #168 item 12: after a reconnect, a history value refreshes the mute.
    /// A live change of the same connection still wins over a later chunk.
    #[test]
    fn a_reconnect_lets_a_history_mute_refresh_the_row() {
        const CHAT: &str = "111@s.whatsapp.net";
        let mut inbox = Inbox::default();
        inbox.apply_mute(CHAT, Mute::Forever);
        let rows = inbox.apply_history(mute_chunk(CHAT, Mute::Off), Vec::new());
        assert!(
            upserts(&rows)[0].muted,
            "the live change of this connection wins"
        );

        inbox.new_connection();
        let rows = inbox.apply_history(mute_chunk(CHAT, Mute::Off), Vec::new());
        assert!(
            !upserts(&rows)[0].muted,
            "the phone unmuted it while offline"
        );

        inbox.apply_mute(CHAT, Mute::Forever);
        let rows = inbox.apply_history(mute_chunk(CHAT, Mute::Off), Vec::new());
        assert!(upserts(&rows)[0].muted, "a new live change wins again");
    }

    /// #168 item 13: a timed mute becomes Off when its end passes. Its row
    /// comes once, not muted, so its unread counts in the title again.
    #[test]
    fn an_expired_mute_turns_off_and_counts_in_the_title_again() {
        const CHAT: &str = "111@s.whatsapp.net";
        let mut inbox = Inbox::default();
        let end = now_ms() + 60_000;
        inbox.apply_mute(CHAT, Mute::UntilMs(end));
        let rows = inbox.apply_messages(vec![
            message(CHAT, "a", "one", 1),
            message(CHAT, "b", "two", 2),
        ]);
        let last = upserts(&rows).into_iter().last().expect("row");
        assert_eq!(last.unread, 2);
        assert_eq!(title_count(&[last]), 0, "a muted chat is not in the title");
        assert_eq!(inbox.next_mute_end(), Some(end));
        assert!(inbox.expire_mutes(end - 1).is_empty(), "not yet");

        let rows = inbox.expire_mutes(end);
        assert_eq!(upserts(&rows).len(), 1);
        assert_eq!(title_count(&upserts(&rows)), 2, "its unread counts again");
        assert_eq!(inbox.chats[CHAT].mute, Mute::Off);
        assert_eq!(inbox.next_mute_end(), None);
        assert!(inbox.expire_mutes(end + 1).is_empty(), "one row only");
    }

    /// #168 item 13: a message after the mute end sends the extra row once.
    #[test]
    fn an_ended_mute_sends_its_extra_row_once() {
        const CHAT: &str = "111@s.whatsapp.net";
        let mut inbox = Inbox::default();
        inbox.apply_mute(CHAT, Mute::UntilMs(1));
        let first = inbox.apply_messages(vec![message(CHAT, "a", "one", 10)]);
        assert_eq!(
            upserts(&first).len(),
            2,
            "a row before the message and after it"
        );
        let second = inbox.apply_messages(vec![message(CHAT, "b", "two", 11)]);
        assert_eq!(upserts(&second).len(), 1, "no extra row");
    }

    #[test]
    fn history_builds_titles_previews_and_order() {
        let mut inbox = Inbox::default();
        let events = inbox.apply_history(
            vec![
                HistoryChat {
                    mute: Default::default(),
                    jid: "111@s.whatsapp.net".into(),
                    name: None,
                    unread: 2,
                    timestamp: 10,
                    messages: vec![message("111@s.whatsapp.net", "a", "hi\nsecond line", 10)],
                },
                HistoryChat {
                    mute: Default::default(),
                    jid: "g1@g.us".into(),
                    name: Some("Family".into()),
                    unread: 0,
                    timestamp: 20,
                    messages: Vec::new(),
                },
                HistoryChat {
                    mute: Default::default(),
                    jid: "222@s.whatsapp.net".into(),
                    name: None,
                    unread: 0,
                    timestamp: 5,
                    messages: Vec::new(),
                },
            ],
            vec![("222@s.whatsapp.net".into(), "Bo".into())],
        );
        let rows = upserts(&events);
        assert_eq!(rows.len(), 3);
        let by_id = |id: &str| *rows.iter().find(|row| row.id == id).expect("row");
        let ana = by_id("whatsapp:111@s.whatsapp.net");
        assert_eq!(ana.title, "Ana");
        assert_eq!(ana.preview, "hi");
        assert_eq!(ana.unread, 2);
        assert_eq!(ana.order, 10);
        let family = by_id("whatsapp:g1@g.us");
        assert_eq!(family.title, "Family");
        assert_eq!(family.participant, "Group");
        assert_eq!(by_id("whatsapp:222@s.whatsapp.net").title, "Bo");

        let page = inbox.chat_page();
        let order: Vec<&str> = upserts(&page).iter().map(|row| row.id.as_str()).collect();
        assert_eq!(
            order,
            vec![
                "whatsapp:g1@g.us",
                "whatsapp:111@s.whatsapp.net",
                "whatsapp:222@s.whatsapp.net",
            ]
        );
    }

    /// A live message: the push name, the sender, and its other JID.
    fn live_from(chat: &str, id: &str, name: Option<&str>, alt: Option<&str>) -> WaMessage {
        WaMessage {
            lost_media: false,
            sender_name: name.map(str::to_owned),
            sender_alt: alt.map(str::to_owned),
            ..message(chat, id, "hi", 10)
        }
    }

    /// A LID chat with only a push name asks the device store for its
    /// phone JID. The address-book name of that phone JID then names the
    /// chat in the place of the push name.
    #[test]
    fn a_lid_chat_with_a_push_name_takes_the_contact_name_of_its_phone() {
        let mut inbox = Inbox::default();
        let _ = inbox.apply_contacts(vec![WaContact {
            jid: ANA_PHONE.into(),
            name: Some("Ana Contact".into()),
            lid: None,
            phone: None,
        }]);
        let _ = inbox.apply_messages(vec![live_from(ANA_LID, "m1", Some("Push Ana"), None)]);
        let title = |inbox: &Inbox| match inbox.upsert_event(ANA_LID) {
            Some(AdapterEvent::ConversationUpsert { conversation }) => conversation.title,
            other => panic!("{other:?}"),
        };
        assert_eq!(title(&inbox), "Push Ana");
        assert_eq!(inbox.take_phone_asks(10), vec![ANA_LID.to_string()]);
        let _ = inbox.apply_phones(vec![(ANA_LID.into(), ANA_PHONE.into())]);
        assert_eq!(title(&inbox), "Ana Contact");
        assert_eq!(inbox.other_jid(ANA_LID).as_deref(), Some(ANA_PHONE));
    }

    /// A new chat goes to the shell before its first message, with the push
    /// name of that message. The notification then has the name.
    #[test]
    fn a_new_chat_comes_with_its_name_before_its_message() {
        let mut inbox = Inbox::default();
        let events = inbox.apply_messages(vec![live_from(ANA_LID, "m1", Some("Ana"), None)]);
        assert!(
            matches!(&events[0], AdapterEvent::ConversationUpsert { conversation } if conversation.title == "Ana"),
            "{events:?}"
        );
        assert!(matches!(&events[1], AdapterEvent::MessageReceived { .. }));
        // The next message changes no name: the row comes after it only.
        let events = inbox.apply_messages(vec![live_from(ANA_LID, "m2", Some("Ana"), None)]);
        assert!(matches!(&events[0], AdapterEvent::MessageReceived { .. }));
    }

    /// The push name that the inbox has under the phone JID names the LID
    /// chat of the same person, and the reverse. The live message brings
    /// the pair.
    #[test]
    fn a_lid_chat_takes_the_name_of_its_phone_jid() {
        let mut inbox = Inbox::default();
        let _ = inbox.apply_messages(vec![live_from(ANA_PHONE, "p1", Some("Ana"), None)]);
        let events = inbox.apply_messages(vec![live_from(ANA_LID, "l1", None, Some(ANA_PHONE))]);
        let rows = upserts(&events);
        assert_eq!(rows[0].id, conversation_id(ANA_LID));
        assert_eq!(rows[0].title, "Ana");
        assert_eq!(sender_name(&inbox, &rows_of(&events)[0]), "Ana");

        let mut inbox = Inbox::default();
        let _ = inbox.apply_messages(vec![live_from(ANA_LID, "l1", Some("Bia"), None)]);
        let _ = inbox.apply_messages(vec![WaMessage {
            lost_media: false,
            sender_name: None,
            ..message(ANA_PHONE, "p0", "old", 1)
        }]);
        let events =
            inbox.apply_messages(vec![live_from(ANA_LID, "l2", Some("Bia"), Some(ANA_PHONE))]);
        assert!(upserts(&events).iter().all(|row| row.title == "Bia"));
        assert_eq!(moved(&events), ana_moved());
    }

    /// The moved chats: the old id and the new id.
    fn moved(events: &[AdapterEvent]) -> Vec<(String, String)> {
        events
            .iter()
            .filter_map(|event| match event {
                AdapterEvent::ConversationMoved { from, to, .. } => {
                    Some((from.clone(), to.clone()))
                }
                _ => None,
            })
            .collect()
    }

    fn ana_moved() -> Vec<(String, String)> {
        vec![(conversation_id(ANA_PHONE), conversation_id(ANA_LID))]
    }

    fn ids_of(inbox: &Inbox, jid: &str) -> Vec<String> {
        inbox.chats[jid]
            .messages
            .iter()
            .map(|row| row.id.clone())
            .collect()
    }

    /// An inbox with one person in two chats, and no known pair.
    fn two_chats_of_ana() -> Inbox {
        let mut inbox = Inbox::default();
        let _ = inbox.apply_messages(vec![
            message(ANA_PHONE, "p1", "one", 10),
            message(ANA_LID, "l1", "two", 11),
            message(ANA_PHONE, "p2", "three", 12),
        ]);
        assert_eq!(inbox.chats.len(), 2);
        inbox
    }

    /// WhatsApp uses the LID and the phone JID for one chat. When the pair
    /// is known, the two chats are one, under the LID.
    #[test]
    fn the_lid_chat_and_the_phone_chat_of_a_person_become_one() {
        let mut inbox = two_chats_of_ana();
        let _ = inbox.apply_mute(ANA_PHONE, Mute::Forever);
        let events = inbox.apply_phones(vec![(ANA_LID.into(), ANA_PHONE.into())]);
        assert_eq!(moved(&events), ana_moved());
        assert_eq!(ids_of(&inbox, ANA_LID), ["p1", "l1", "p2"]);
        assert_eq!(inbox.chats.len(), 1);
        assert_eq!(inbox.chats[ANA_LID].unread, 3);
        assert_eq!(inbox.chats[ANA_LID].mute, Mute::Forever);

        // Each later event of the phone JID goes to that chat.
        let events = inbox.apply_messages(vec![message(ANA_PHONE, "p3", "four", 13)]);
        assert_eq!(
            rows_of(&events)[0].conversation_id,
            conversation_id(ANA_LID)
        );
        let _ = inbox.apply_history(
            vec![HistoryChat {
                jid: ANA_PHONE.into(),
                name: None,
                unread: 0,
                timestamp: 13,
                messages: vec![message(ANA_PHONE, "p0", "zero", 9)],
                mute: Mute::Off,
            }],
            Vec::new(),
        );
        assert_eq!(inbox.chats.len(), 1);
        assert_eq!(ids_of(&inbox, ANA_LID), ["p0", "p1", "l1", "p2", "p3"]);
        assert!(inbox.open_chat(ANA_PHONE).is_some(), "an old id opens it");
    }

    fn saved_inbox(inbox: &Inbox) -> SavedInbox {
        let changes = inbox.changes(&SavedHashes::default());
        SavedInbox {
            chats: changes
                .chats
                .into_iter()
                .map(|(jid, _, chat)| (jid, chat))
                .collect(),
            phones: changes.phones.map(|table| table.1).unwrap_or_default(),
            ..SavedInbox::default()
        }
    }

    /// A cache with two chats of one person loads as one chat, and the next
    /// save removes the row of the phone JID.
    #[test]
    fn two_saved_chats_of_a_person_load_as_one() {
        let mut saved = saved_inbox(&two_chats_of_ana());
        saved.phones = vec![(ANA_LID.into(), ANA_PHONE.into())];
        let mut inbox = Inbox::default();
        let hashes = inbox.restore(saved);
        assert_eq!(ids_of(&inbox, ANA_LID), ["p1", "l1", "p2"]);
        let changes = inbox.changes(&hashes);
        assert_eq!(changes.removed, vec![ANA_PHONE.to_string()]);
        assert_eq!(changes.chats.len(), 1);
        assert_eq!(upserts(&inbox.chat_page()).len(), 1);
        // The app did not listen at the join: it hears the old id later.
        assert_eq!(moved(&inbox.moved_chats()), ana_moved());
    }

    /// An open phone chat stays open under its LID, with the messages of
    /// both chats.
    #[test]
    fn an_open_phone_chat_stays_open_under_its_lid() {
        let mut inbox = two_chats_of_ana();
        let _ = inbox.view(Some(ANA_PHONE));
        let events = inbox.apply_phones(vec![(ANA_LID.into(), ANA_PHONE.into())]);
        assert_eq!(moved(&events), ana_moved());
        let rows = rows_of(&events);
        assert!(rows.iter().any(|row| row.id == "p1"));
        assert!(
            rows.iter()
                .all(|row| row.conversation_id == conversation_id(ANA_LID))
        );
        assert_eq!(inbox.open.as_deref(), Some(ANA_LID));
        let _ = inbox.apply_messages(vec![message(ANA_PHONE, "p3", "four", 13)]);
        assert_eq!(inbox.chats[ANA_LID].unread, 0, "the user reads it");
    }

    /// A phone chat with no known LID asks for it one time.
    #[test]
    fn a_phone_chat_asks_for_its_lid() {
        let mut inbox = Inbox::default();
        let _ = inbox.apply_messages(vec![message(ANA_PHONE, "p1", "one", 10)]);
        assert_eq!(inbox.take_phone_asks(10), vec![ANA_PHONE.to_string()]);
        assert!(inbox.take_phone_asks(10).is_empty());
    }

    /// A LID chat with no name shows the phone number when the inbox knows
    /// it, not the digits of the LID.
    #[test]
    fn a_lid_chat_with_no_name_shows_its_phone_number() {
        let mut inbox = Inbox::default();
        let events = inbox.apply_messages(vec![live_from(ANA_LID, "l1", None, Some(ANA_PHONE))]);
        assert_eq!(upserts(&events)[0].title, "+55 11 99999-0000");
    }

    /// An address-book name wins over a push name, for the chat title and
    /// for a group sender, under the LID and under the phone JID. A removed
    /// contact gives the push name back.
    #[test]
    fn an_address_book_name_names_the_chat_and_the_sender() {
        let mut inbox = Inbox::default();
        let _ = inbox.apply_messages(vec![live_from(ANA_PHONE, "p1", Some("Ana"), None)]);
        let rows = inbox.apply_contacts(vec![WaContact {
            jid: ANA_PHONE.into(),
            name: Some("Ana Maria".into()),
            lid: Some(ANA_LID.into()),
            phone: None,
        }]);
        assert_eq!(upserts(&rows)[0].title, "Ana Maria");
        let group = inbox.apply_messages(vec![WaMessage {
            lost_media: false,
            sender_jid: Some(ANA_LID.into()),
            ..message(GROUP, "g1", "hi all", 11)
        }]);
        assert_eq!(sender_name(&inbox, &rows_of(&group)[0]), "Ana Maria");

        let rows = inbox.apply_contacts(vec![WaContact {
            jid: ANA_LID.into(),
            name: None,
            lid: None,
            phone: None,
        }]);
        assert_eq!(upserts(&rows)[0].title, "Ana");
    }

    /// The push names, the address-book names, and the LID pairs go to the
    /// disk and come back. A LID chat has its name after a restart.
    #[test]
    fn the_names_and_the_pairs_come_back_after_a_restart() {
        let mut inbox = Inbox::default();
        let _ = inbox.apply_messages(vec![live_from(ANA_PHONE, "p1", Some("Ana"), None)]);
        let _ = inbox.apply_messages(vec![live_from(ANA_LID, "l1", None, Some(ANA_PHONE))]);
        let _ = inbox.apply_contacts(vec![WaContact {
            jid: "5511888880000@s.whatsapp.net".into(),
            name: Some("Caio".into()),
            lid: None,
            phone: None,
        }]);
        let changes = inbox.changes(&SavedHashes::default());
        let saved = SavedInbox {
            chats: changes
                .chats
                .iter()
                .map(|(jid, _, chat)| (jid.clone(), chat.clone()))
                .collect(),
            names: changes.names.clone().expect("names").1,
            contacts: changes.contacts.clone().expect("contacts").1,
            phones: changes.phones.clone().expect("phones").1,
            pictures: Vec::new(),
        };
        let mut restored = Inbox::default();
        let hashes = restored.restore(saved);
        assert!(restored.changes(&hashes).is_empty(), "restored = saved");
        let page = restored.chat_page();
        let lid = upserts(&page)
            .into_iter()
            .find(|row| row.id == conversation_id(ANA_LID))
            .expect("lid chat");
        assert_eq!(lid.title, "Ana");
        assert_eq!(
            restored
                .contact_name("5511888880000@s.whatsapp.net")
                .as_deref(),
            Some("Caio")
        );
    }

    #[test]
    fn unknown_dm_falls_back_to_the_number() {
        let mut inbox = Inbox::default();
        let mut row = message("333@s.whatsapp.net", "x", "yo", 1);
        row.sender_name = None;
        let events = inbox.apply_messages(vec![row]);
        assert_eq!(upserts(&events)[0].title, "+333");
        let lid = inbox.apply_messages(vec![WaMessage {
            lost_media: false,
            sender_name: None,
            ..message("abc@lid", "y", "yo", 1)
        }]);
        assert_eq!(upserts(&lid)[0].title, "Unknown contact");
    }

    #[test]
    fn open_chat_resets_unread_and_returns_latest_messages() {
        let mut inbox = Inbox::default();
        let chat = "111@s.whatsapp.net";
        let history: Vec<WaMessage> = (0..(OPEN_CHAT_MESSAGES as i64 + 5))
            .map(|n| message(chat, &format!("m{n:03}"), &format!("body {n}"), n))
            .collect();
        inbox.apply_history(
            vec![HistoryChat {
                mute: Default::default(),
                jid: chat.into(),
                name: None,
                unread: 4,
                timestamp: 0,
                messages: history,
            }],
            Vec::new(),
        );
        let events = inbox.open_chat(chat).expect("known chat");
        assert_eq!(upserts(&events)[0].unread, 0);
        let bodies: Vec<&str> = events
            .iter()
            .filter_map(|event| match event {
                AdapterEvent::MessageReceived { message } => Some(message.id.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(bodies.len(), OPEN_CHAT_MESSAGES);
        assert_eq!(bodies.first().copied(), Some("m005"));
        assert_eq!(bodies.last().copied(), Some("m054"));
        assert!(inbox.open_chat("nope@s.whatsapp.net").is_none());

        // Inbound traffic in the open chat does not raise unread.
        let live = inbox.apply_messages(vec![message(chat, "live", "new", 100)]);
        assert_eq!(upserts(&live)[0].unread, 0);
        let other = inbox.apply_messages(vec![message("9@s.whatsapp.net", "o", "hey", 1)]);
        assert_eq!(upserts(&other)[0].unread, 1);
    }

    #[test]
    fn duplicate_live_messages_do_not_double_count() {
        let mut inbox = Inbox::default();
        let chat = "111@s.whatsapp.net";
        inbox.apply_messages(vec![message(chat, "a", "one", 1)]);
        let events = inbox.apply_messages(vec![message(chat, "a", "one", 1)]);
        assert_eq!(upserts(&events)[0].unread, 1);
    }

    /// A pushed row can notify. A repeat, an opened history page, and a
    /// pending send stay `History` (#32).
    #[test]
    fn a_pushed_message_is_live_and_a_replay_is_history() {
        let mut inbox = Inbox::default();
        let chat = "111@s.whatsapp.net";
        let first = inbox.apply_messages(vec![message(chat, "live", "new", 100)]);
        assert_eq!(received(&first).arrival, Arrival::Live);
        assert!(!upserts(&first)[0].muted);
        let again = inbox.apply_messages(vec![message(chat, "live", "new", 100)]);
        assert_eq!(received(&again).arrival, Arrival::History);
        let opened = inbox.open_chat(chat).expect("known chat");
        assert!(opened.iter().all(|event| match event {
            AdapterEvent::MessageReceived { message } => message.arrival == Arrival::History,
            _ => true,
        }));
        let (_, pending, _) = inbox.begin_send(chat, "out", 101);
        assert_eq!(
            received(std::slice::from_ref(&pending)).arrival,
            Arrival::History
        );
    }

    fn received(events: &[AdapterEvent]) -> &ChatMessage {
        events
            .iter()
            .find_map(|event| match event {
                AdapterEvent::MessageReceived { message } => Some(message),
                _ => None,
            })
            .expect("message")
    }

    #[test]
    fn send_pending_is_replaced_or_removed() {
        let mut inbox = Inbox::default();
        let chat = "111@s.whatsapp.net";
        let (pending, shown, upsert) = inbox.begin_send(chat, "hello", 50);
        match upsert {
            Some(AdapterEvent::ConversationUpsert { conversation }) => {
                assert_eq!(conversation.preview, "hello");
                assert_eq!(conversation.order, 50);
            }
            other => panic!("the send must update the chat row: {other:?}"),
        }
        match shown {
            AdapterEvent::MessageReceived { message } => {
                assert!(message.outbound);
                assert_eq!(message.sender_id, None);
                assert_eq!(message.id, pending);
            }
            other => panic!("unexpected {other:?}"),
        }
        let events = inbox.confirm_send(chat, &pending, "SRV1".into());
        assert!(events.iter().any(|event| matches!(
            event,
            AdapterEvent::MessageReplaced { old_id, message, .. }
                if old_id == &pending && message.id == "SRV1"
        )));

        let (failed, _, _) = inbox.begin_send(chat, "again", 60);
        let events = inbox.fail_send(chat, &failed);
        assert_eq!(
            events,
            vec![delivery_event(chat, &failed, Delivery::Failed)]
        );
        let open = inbox.open_chat(chat).expect("chat");
        let rows: Vec<(String, Delivery)> = open
            .iter()
            .filter_map(|event| match event {
                AdapterEvent::MessageReceived { message } => {
                    Some((message.id.clone(), message.delivery))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            rows,
            vec![
                ("SRV1".to_string(), Delivery::Sent),
                (failed.clone(), Delivery::Failed)
            ]
        );

        let (body, event) = inbox.retry_send(chat, &failed).expect("failed row");
        assert_eq!(body, "again");
        assert_eq!(event, delivery_event(chat, &failed, Delivery::Pending));
        assert!(
            inbox.retry_send(chat, &failed).is_none(),
            "only a failed row"
        );
        assert!(inbox.retry_send(chat, "SRV1").is_none());
    }

    #[test]
    fn confirm_after_echo_keeps_one_copy() {
        let mut inbox = Inbox::default();
        let chat = "111@s.whatsapp.net";
        let (pending, _, _) = inbox.begin_send(chat, "hello", 50);
        let mut echo = message(chat, "SRV1", "hello", 50);
        echo.from_me = true;
        inbox.apply_messages(vec![echo]);
        inbox.confirm_send(chat, &pending, "SRV1".into());
        let open = inbox.open_chat(chat).expect("chat");
        let count = open
            .iter()
            .filter(|event| matches!(event, AdapterEvent::MessageReceived { .. }))
            .count();
        assert_eq!(count, 1);
    }

    /// Codex r4093058047: a chat the user left counts unread again.
    #[test]
    fn leaving_a_chat_counts_its_messages_unread_again() {
        let mut inbox = Inbox::default();
        let chat = "111@s.whatsapp.net";
        inbox.apply_messages(vec![message(chat, "a", "one", 1)]);
        let read = inbox.view(Some(chat)).expect("marks the chat read");
        assert!(matches!(
            read,
            AdapterEvent::ConversationUpsert { conversation } if conversation.unread == 0
        ));
        let events = inbox.apply_messages(vec![message(chat, "b", "two", 2)]);
        assert_eq!(upserts(&events)[0].unread, 0, "the viewed chat stays read");

        assert!(inbox.view(None).is_none());
        let events = inbox.apply_messages(vec![message(chat, "c", "three", 3)]);
        assert_eq!(upserts(&events)[0].unread, 1, "a left chat counts again");

        // Viewing another chat also leaves this one.
        inbox.view(Some("222@s.whatsapp.net"));
        let events = inbox.apply_messages(vec![message(chat, "d", "four", 4)]);
        assert_eq!(upserts(&events)[0].unread, 2);
    }

    /// #98 (Codex r4104217030): a chat read here and then left stays read
    /// when a later history chunk repeats the phone's older unread count.
    /// Only inbound messages newer than the read count.
    #[test]
    fn a_chat_read_here_stays_read_after_a_later_chunk() {
        let mut inbox = Inbox::default();
        let chat = "111@s.whatsapp.net";
        let chunk = |unread: u32, messages: Vec<WaMessage>| HistoryChat {
            mute: Default::default(),
            jid: chat.into(),
            name: None,
            unread,
            timestamp: 10,
            messages,
        };
        inbox.apply_history(
            vec![chunk(3, vec![message(chat, "a", "one", 10)])],
            Vec::new(),
        );
        assert!(inbox.view(Some(chat)).is_some(), "viewing marks it read");
        inbox.view(None);

        // The phone still reports 3 unread: the chat stays read.
        let events = inbox.apply_history(vec![chunk(3, Vec::new())], Vec::new());
        assert_eq!(upserts(&events)[0].unread, 0);

        // A newer inbound message in a chunk counts; an own message does not.
        let mut own = message(chat, "c", "mine", 12);
        own.from_me = true;
        let events = inbox.apply_history(
            vec![chunk(5, vec![message(chat, "b", "new", 11), own])],
            Vec::new(),
        );
        assert_eq!(upserts(&events)[0].unread, 1);

        // A chat never read here still takes the phone's count.
        let other = "222@s.whatsapp.net";
        let events = inbox.apply_history(
            vec![HistoryChat {
                mute: Default::default(),
                jid: other.into(),
                name: None,
                unread: 4,
                timestamp: 1,
                messages: Vec::new(),
            }],
            Vec::new(),
        );
        assert_eq!(upserts(&events)[0].unread, 4);
    }

    /// Codex r4131089163: a chat read here counts every new inbound message,
    /// also past the 200-row cache and in the read second, and a repeat of
    /// a chunk does not count twice.
    #[test]
    fn unread_after_a_read_counts_events_not_cached_rows() {
        let mut inbox = Inbox::default();
        let chat = "111@s.whatsapp.net";
        let chunk = |messages: Vec<WaMessage>| HistoryChat {
            mute: Default::default(),
            jid: chat.into(),
            name: None,
            unread: 0,
            timestamp: 10,
            messages,
        };
        inbox.apply_history(
            vec![chunk(vec![message(chat, "seen", "one", 10)])],
            Vec::new(),
        );
        inbox.view(Some(chat));
        inbox.view(None);

        let flood: Vec<WaMessage> = (0..(MESSAGES_PER_CHAT + 50))
            .map(|n| {
                message(
                    chat,
                    &format!("n{n:04}"),
                    "new",
                    11 + i64::try_from(n).expect("small"),
                )
            })
            .collect();
        let events = inbox.apply_history(vec![chunk(flood.clone())], Vec::new());
        let total = u32::try_from(MESSAGES_PER_CHAT + 50).expect("small");
        assert_eq!(upserts(&events)[0].unread, total, "past the row cache");
        let events = inbox.apply_history(vec![chunk(flood)], Vec::new());
        assert_eq!(upserts(&events)[0].unread, total, "a repeat does not count");

        // The read second: a new message there counts; a seen one does not.
        let mut inbox = Inbox::default();
        inbox.apply_history(
            vec![chunk(vec![message(chat, "seen", "one", 10)])],
            Vec::new(),
        );
        inbox.view(Some(chat));
        inbox.view(None);
        let events = inbox.apply_history(
            vec![chunk(vec![
                message(chat, "seen", "one", 10),
                message(chat, "same-second", "two", 10),
            ])],
            Vec::new(),
        );
        assert_eq!(upserts(&events)[0].unread, 1);
    }

    fn own(chat: &str, id: &str, timestamp: i64) -> WaMessage {
        WaMessage {
            lost_media: false,
            from_me: true,
            ..message(chat, id, "mine", timestamp)
        }
    }

    /// A read on the phone clears the count here. A message after that read
    /// stays unread, and a copy of a read message does not count again.
    #[test]
    fn a_read_on_another_device_clears_the_count() {
        let mut inbox = Inbox::default();
        let chat = "111@s.whatsapp.net";
        inbox.apply_messages(vec![
            message(chat, "a", "one", 10),
            message(chat, "b", "two", 11),
            message(chat, "c", "three", 20),
        ]);
        assert_eq!(inbox.chats[chat].unread, 3);

        let row = inbox.read_elsewhere(chat, 12).expect("the count changed");
        let AdapterEvent::ConversationUpsert { conversation } = row else {
            panic!("a chat row");
        };
        assert_eq!(conversation.unread, 1, "the message after the read stays");

        // An older read changes nothing, and it sends no row.
        assert!(inbox.read_elsewhere(chat, 5).is_none());
        assert_eq!(inbox.chats[chat].unread, 1);

        assert!(inbox.read_elsewhere(chat, 30).is_some());
        assert_eq!(inbox.chats[chat].unread, 0);
        // A history copy of a read message does not count again.
        let events = inbox.apply_history(
            vec![HistoryChat {
                mute: Default::default(),
                jid: chat.into(),
                name: None,
                unread: 3,
                timestamp: 20,
                messages: vec![message(chat, "c", "three", 20)],
            }],
            Vec::new(),
        );
        assert_eq!(upserts(&events)[0].unread, 0);
        let events = inbox.apply_messages(vec![message(chat, "d", "four", 31)]);
        assert_eq!(upserts(&events)[0].unread, 1, "a new message counts");

        // A chat that the inbox does not have gets no row.
        assert!(inbox.read_elsewhere("999@s.whatsapp.net", 40).is_none());
        assert!(!inbox.chats.contains_key("999@s.whatsapp.net"));
    }

    /// An own message from another device says that the user saw the chat
    /// there. An inbound message after it stays unread.
    #[test]
    fn an_own_message_from_another_device_clears_the_count() {
        let mut inbox = Inbox::default();
        let chat = "111@s.whatsapp.net";
        inbox.apply_messages(vec![
            message(chat, "a", "one", 10),
            message(chat, "b", "two", 11),
        ]);
        let events = inbox.apply_messages(vec![own(chat, "mine", 12)]);
        assert_eq!(upserts(&events).last().expect("row").unread, 0);

        // An own message that is older than an inbound one keeps that one.
        let mut inbox = Inbox::default();
        inbox.apply_messages(vec![
            message(chat, "a", "one", 10),
            message(chat, "c", "three", 20),
        ]);
        let events = inbox.apply_messages(vec![own(chat, "late", 15)]);
        assert_eq!(upserts(&events).last().expect("row").unread, 1);
    }

    /// A read that names the other JID of a person finds the chat.
    #[test]
    fn a_read_finds_the_chat_by_its_other_jid() {
        let mut inbox = Inbox::default();
        let phone = "111@s.whatsapp.net";
        let lid = "777@lid";
        inbox.apply_messages(vec![message(phone, "a", "one", 10)]);
        let _ = inbox.apply_phones(vec![(lid.into(), phone.into())]);
        assert!(inbox.read_elsewhere(phone, 10).is_some());
        assert_eq!(inbox.chats[lid].unread, 0);
        assert!(!inbox.chats.contains_key(phone));
    }

    /// Codex r4131622220: after a local read, a live redelivery of an id
    /// that left the capped cache does not count again.
    #[test]
    fn a_redelivered_live_message_counts_once_after_a_read() {
        let mut inbox = Inbox::default();
        let chat = "111@s.whatsapp.net";
        inbox.apply_messages(vec![message(chat, "seen", "one", 1)]);
        inbox.view(Some(chat));
        inbox.view(None);
        let live: Vec<WaMessage> = (0..(MESSAGES_PER_CHAT + 50))
            .map(|n| {
                message(
                    chat,
                    &format!("l{n:04}"),
                    "new",
                    2 + i64::try_from(n).expect("small"),
                )
            })
            .collect();
        let first = live[0].clone();
        inbox.apply_messages(live);
        let total = u32::try_from(MESSAGES_PER_CHAT + 50).expect("small");
        assert!(
            !inbox.chats[chat]
                .messages
                .iter()
                .any(|row| row.id == first.id),
            "the first live row left the cache"
        );
        let events = inbox.apply_messages(vec![first]);
        assert_eq!(
            upserts(&events)[0].unread,
            total,
            "a redelivery does not count"
        );
    }

    /// Codex r4132341446: a read keeps every seen inbound id, not only the
    /// ids of the read second. After newer rows evict an older read id, a
    /// live redelivery does not count. A new id in that second still does.
    #[test]
    fn a_read_id_evicted_from_the_cache_does_not_count_again() {
        let mut inbox = Inbox::default();
        let chat = "111@s.whatsapp.net";
        inbox.apply_messages(vec![
            message(chat, "old", "one", 1),
            message(chat, "newer", "two", 2),
        ]);
        inbox.view(Some(chat));
        let flood: Vec<WaMessage> = (0..MESSAGES_PER_CHAT)
            .map(|n| {
                message(
                    chat,
                    &format!("n{n:04}"),
                    "new",
                    3 + i64::try_from(n).expect("small"),
                )
            })
            .collect();
        inbox.apply_messages(flood);
        assert!(
            !inbox.chats[chat].messages.iter().any(|row| row.id == "old"),
            "the older row left the cache"
        );
        inbox.view(None);
        let events = inbox.apply_messages(vec![message(chat, "old", "one", 1)]);
        assert_eq!(upserts(&events)[0].unread, 0, "a redelivery does not count");
        let read_at = inbox.chats[chat].read_at.expect("read");
        let events = inbox.apply_messages(vec![message(chat, "fresh", "same second", read_at)]);
        assert_eq!(
            upserts(&events)[0].unread,
            1,
            "a new id in the read second counts"
        );
    }

    /// #158 review: a read drops handled ids older than the read point.
    /// 10,000 messages with a read after each keep the set tiny.
    #[test]
    fn many_reads_keep_handled_small() {
        let mut inbox = Inbox::default();
        let chat = "111@s.whatsapp.net";
        let mut largest = 0;
        for n in 0..10_000_i64 {
            inbox.apply_messages(vec![message(chat, &format!("m{n}"), "new", n + 1)]);
            inbox.view(Some(chat));
            inbox.view(None);
            largest = largest.max(inbox.chats[chat].handled.len());
        }
        assert!(largest <= 2, "a read drops older ids, got {largest}");
        assert_eq!(inbox.chats[chat].unread, 0);
    }

    /// #158 review: a chat read once and then ignored keeps `handled` below
    /// the cap.
    #[test]
    fn a_busy_chat_after_one_read_keeps_handled_below_the_cap() {
        let mut inbox = Inbox::default();
        let chat = "111@s.whatsapp.net";
        inbox.apply_messages(vec![message(chat, "seen", "one", 1)]);
        inbox.view(Some(chat));
        inbox.view(None);
        let flood: u32 = 10_000;
        for n in 0..flood {
            inbox.apply_messages(vec![message(
                chat,
                &format!("n{n:05}"),
                "new",
                2 + i64::from(n),
            )]);
            assert!(inbox.chats[chat].handled.len() <= HANDLED_PER_CHAT);
        }
        assert_eq!(inbox.chats[chat].unread, flood);
        assert!(!inbox.chats[chat].handled.contains_key("n00000"));
        let events =
            inbox.apply_messages(vec![message(chat, "fresh", "new", 2 + i64::from(flood))]);
        assert_eq!(upserts(&events)[0].unread, flood + 1);
    }

    /// #168 item 5: a cap trim keeps the read point. A late new message
    /// older than the ids that stay, but not older than the read, counts.
    #[test]
    fn a_cap_trim_keeps_the_read_point() {
        let mut inbox = Inbox::default();
        let chat = "111@s.whatsapp.net";
        inbox.apply_messages(vec![message(chat, "seen", "one", 1)]);
        inbox.view(Some(chat));
        inbox.view(None);
        let flood = u32::try_from(HANDLED_PER_CHAT + 1).expect("small");
        let messages: Vec<WaMessage> = (0..flood)
            .map(|n| message(chat, &format!("n{n:05}"), "new", 10 + i64::from(n)))
            .collect();
        inbox.apply_messages(messages);
        assert_eq!(
            inbox.chats[chat].read_at,
            Some(1),
            "the trim keeps the read point"
        );
        let events = inbox.apply_messages(vec![message(chat, "late", "late push", 5)]);
        assert_eq!(upserts(&events)[0].unread, flood + 1);
    }

    /// #168 item 6: a chunk time newer than its rows does not lift the read
    /// point. A message between them was not seen, so it counts.
    #[test]
    fn a_chunk_time_past_its_rows_does_not_lift_the_read_point() {
        let mut inbox = Inbox::default();
        let chat = "111@s.whatsapp.net";
        inbox.apply_history(
            vec![HistoryChat {
                mute: Default::default(),
                jid: chat.into(),
                name: None,
                unread: 0,
                timestamp: 100,
                messages: vec![message(chat, "a", "seen", 90)],
            }],
            Vec::new(),
        );
        inbox.view(Some(chat));
        inbox.view(None);
        assert_eq!(inbox.chats[chat].read_at, Some(90));
        let events = inbox.apply_messages(vec![message(chat, "b", "not seen", 95)]);
        assert_eq!(upserts(&events)[0].unread, 1);

        // With no row, the chunk time is the read point.
        let empty = "222@s.whatsapp.net";
        inbox.apply_history(
            vec![HistoryChat {
                mute: Default::default(),
                jid: empty.into(),
                name: None,
                unread: 0,
                timestamp: 50,
                messages: Vec::new(),
            }],
            Vec::new(),
        );
        inbox.view(Some(empty));
        inbox.view(None);
        assert_eq!(inbox.chats[empty].read_at, Some(50));
    }

    /// #168 item 7: an echo that wins over a pending send gives the chat the
    /// server time back, also when the local clock is ahead.
    #[test]
    fn an_echo_before_confirm_restores_the_chat_time() {
        let mut inbox = Inbox::default();
        let chat = "111@s.whatsapp.net";
        inbox.apply_messages(vec![message(chat, "a", "before", 60)]);
        let (pending, _, _) = inbox.begin_send(chat, "mine", 100);
        let mut echo = message(chat, "SRV1", "mine", 80);
        echo.from_me = true;
        inbox.apply_messages(vec![echo]);
        let events = inbox.confirm_send(chat, &pending, "SRV1".into());
        let row = upserts(&events)[0];
        assert_eq!(row.last_at, 80);
        assert_eq!(row.order, 80);
    }

    /// #158 review: messages with one equal time also keep `handled` below
    /// the cap. The oldest arrivals go first.
    #[test]
    fn equal_times_keep_handled_below_the_cap() {
        let mut inbox = Inbox::default();
        let chat = "111@s.whatsapp.net";
        inbox.apply_messages(vec![message(chat, "seen", "one", 0)]);
        inbox.view(Some(chat));
        inbox.view(None);
        let flood: u32 = 10_000;
        for n in 0..flood {
            inbox.apply_messages(vec![message(chat, &format!("n{n:05}"), "new", 0)]);
        }
        let record = &inbox.chats[chat];
        assert!(record.handled.len() <= HANDLED_PER_CHAT);
        assert!(
            !record.handled.contains_key("n00000"),
            "the oldest went first"
        );
        assert!(record.handled.contains_key("n09999"));
        assert_eq!(record.unread, flood);
    }

    /// #158 review: an id that cannot count does not go into `handled`.
    #[test]
    fn only_ids_that_can_count_are_handled() {
        let mut inbox = Inbox::default();
        let chat = "111@s.whatsapp.net";
        inbox.apply_messages(vec![message(chat, "a", "one", 1)]);
        inbox.view(Some(chat));
        inbox.view(None);
        let mut mine = message(chat, "mine", "sent on the phone", 2);
        mine.from_me = true;
        inbox.apply_messages(vec![mine]);
        assert!(!inbox.chats[chat].handled.contains_key("mine"));
    }

    /// #158 review: after a read, a message older than the read point does
    /// not count, live or from history. One rule for both paths.
    #[test]
    fn a_message_older_than_the_read_point_counts_on_neither_path() {
        let mut inbox = Inbox::default();
        let chat = "111@s.whatsapp.net";
        inbox.apply_messages(vec![message(chat, "a", "one", 10)]);
        inbox.view(Some(chat));
        inbox.view(None);
        let events = inbox.apply_messages(vec![message(chat, "late", "live", 5)]);
        assert_eq!(upserts(&events)[0].unread, 0);
        let events = inbox.apply_history(
            vec![HistoryChat {
                mute: Default::default(),
                jid: chat.into(),
                name: None,
                unread: 0,
                timestamp: 10,
                messages: vec![message(chat, "old", "history", 6)],
            }],
            Vec::new(),
        );
        assert_eq!(upserts(&events)[0].unread, 0);
        let events = inbox.apply_messages(vec![message(chat, "new", "live", 10)]);
        assert_eq!(
            upserts(&events)[0].unread,
            1,
            "the read second still counts"
        );
    }

    /// #158 review: a confirmed send with no echo leaves `optimistic` when
    /// its row leaves the cache.
    #[test]
    fn a_confirmed_send_without_an_echo_leaves_with_its_row() {
        let mut inbox = Inbox::default();
        let chat = "111@s.whatsapp.net";
        let (pending, _, _) = inbox.begin_send(chat, "first", 1);
        inbox.confirm_send(chat, &pending, "SRV1".into());
        let flood: Vec<WaMessage> = (0..MESSAGES_PER_CHAT)
            .map(|n| {
                message(
                    chat,
                    &format!("n{n:04}"),
                    "new",
                    2 + i64::try_from(n).expect("small"),
                )
            })
            .collect();
        inbox.apply_messages(flood);
        let (pending, _, _) = inbox.begin_send(chat, "second", 1_000);
        inbox.confirm_send(chat, &pending, "SRV2".into());
        let optimistic = &inbox.chats[chat].optimistic;
        assert!(!optimistic.contains("SRV1"), "its row left the cache");
        assert!(optimistic.contains("SRV2"));
    }

    /// #158 review: the read point is server time, not a local send time.
    /// A later inbound message with an earlier server time still counts.
    #[test]
    fn the_read_point_uses_server_time_not_a_local_send() {
        let mut inbox = Inbox::default();
        let chat = "111@s.whatsapp.net";
        inbox.apply_messages(vec![message(chat, "a", "one", 10)]);
        // A local send with a clock far ahead of the server's.
        let _ = inbox.begin_send(chat, "mine", 1_000);
        inbox.view(Some(chat));
        inbox.view(None);
        let events = inbox.apply_history(
            vec![HistoryChat {
                mute: Default::default(),
                jid: chat.into(),
                name: None,
                unread: 0,
                timestamp: 20,
                messages: vec![message(chat, "b", "server twenty", 20)],
            }],
            Vec::new(),
        );
        assert_eq!(upserts(&events)[0].unread, 1);
    }

    /// Codex r4132341439: `confirm_send` drops the `pending:` prefix and keeps
    /// the local clock. The read point must not use that clock. An inbound
    /// message between the last server time and the local time still counts.
    #[test]
    fn a_confirmed_local_send_does_not_move_the_read_point() {
        let mut inbox = Inbox::default();
        let chat = "111@s.whatsapp.net";
        inbox.apply_messages(vec![message(chat, "a", "one", 10)]);
        let (pending, _, _) = inbox.begin_send(chat, "mine", 1_000);
        inbox.confirm_send(chat, &pending, "SRV1".into());
        let record = inbox.chats.get(chat).expect("chat");
        assert!(
            record.messages.iter().any(|row| row.id == "SRV1"),
            "the row is no longer pending"
        );
        assert!(record.messages.iter().all(|row| row.id != pending));
        inbox.view(Some(chat));
        inbox.view(None);
        let events = inbox.apply_history(
            vec![HistoryChat {
                mute: Default::default(),
                jid: chat.into(),
                name: None,
                unread: 0,
                timestamp: 20,
                messages: vec![message(chat, "b", "server twenty", 20)],
            }],
            Vec::new(),
        );
        assert_eq!(upserts(&events)[0].unread, 1);

        // A server copy replaces the local clock. The read point can move
        // to that time, and a message before it does not count.
        let mut echo = message(chat, "SRV1", "mine", 30);
        echo.from_me = true;
        inbox.apply_messages(vec![echo]);
        inbox.view(Some(chat));
        inbox.view(None);
        let events = inbox.apply_history(
            vec![HistoryChat {
                mute: Default::default(),
                jid: chat.into(),
                name: None,
                unread: 0,
                timestamp: 40,
                messages: vec![
                    message(chat, "c", "before the echo", 25),
                    message(chat, "d", "after the echo", 40),
                ],
            }],
            Vec::new(),
        );
        assert_eq!(upserts(&events)[0].unread, 1);
    }

    /// Codex r4132803796: an echo under the server id can arrive before
    /// confirm, with a clock ahead of the local send. The row that survives
    /// keeps that server clock, so opening the chat does not take the local
    /// clock as the read point. A later message between the two clocks does
    /// not count.
    #[test]
    fn an_echo_before_confirm_keeps_the_server_clock() {
        let mut inbox = Inbox::default();
        let chat = "111@s.whatsapp.net";
        inbox.apply_messages(vec![message(chat, "a", "one", 40)]);
        let local = 50;
        let server = 80;
        let (pending, _, _) = inbox.begin_send(chat, "mine", local);
        let mut echo = message(chat, "SRV1", "mine", server);
        echo.from_me = true;
        inbox.apply_messages(vec![echo]);
        let events = inbox.confirm_send(chat, &pending, "SRV1".into());
        assert!(events.iter().any(|event| matches!(
            event,
            AdapterEvent::MessageReplaced { old_id, message, .. }
                if old_id == &pending && message.id == "SRV1" && message.sent_at == server
        )));

        let record = inbox.chats.get(chat).expect("chat");
        let rows: Vec<_> = record
            .messages
            .iter()
            .filter(|row| row.id == "SRV1")
            .collect();
        assert_eq!(rows.len(), 1, "the echo and the pending row are one");
        assert_eq!(rows[0].timestamp, server, "the server clock survives");
        assert!(
            !record.optimistic.contains("SRV1"),
            "a server-stamped row is not a local clock"
        );
        assert!(record.messages.iter().all(|row| row.id != pending));

        inbox.view(Some(chat));
        inbox.view(None);
        assert_eq!(
            inbox.chats[chat].read_at,
            Some(server),
            "the read point is the server clock"
        );
        let events = inbox.apply_history(
            vec![HistoryChat {
                mute: Default::default(),
                jid: chat.into(),
                name: None,
                unread: 0,
                timestamp: server,
                messages: vec![
                    message(chat, "between", "after the local clock", local + 20),
                    message(chat, "after", "after the server clock", server + 10),
                ],
            }],
            Vec::new(),
        );
        assert_eq!(
            upserts(&events)[0].unread,
            1,
            "only the message after the server clock counts"
        );
    }

    /// Codex r4131089177: a dropped send gives the chat its time back.
    #[test]
    fn a_dropped_send_restores_the_chat_time() {
        let mut inbox = Inbox::default();
        let chat = "111@s.whatsapp.net";
        inbox.apply_history(
            vec![HistoryChat {
                mute: Default::default(),
                jid: chat.into(),
                name: None,
                unread: 0,
                timestamp: 5,
                messages: vec![message(chat, "a", "before", 5)],
            }],
            Vec::new(),
        );
        let (pending, _, _) = inbox.begin_send(chat, "failed", 100);
        let events = inbox.drop_send(chat, &pending);
        let row = upserts(&events)[0];
        assert_eq!(row.order, 5);
        assert_eq!(row.last_at, 5);
        assert_eq!(row.preview, "before");

        // With no message left, the history time stays.
        let other = "222@s.whatsapp.net";
        inbox.apply_history(
            vec![HistoryChat {
                mute: Default::default(),
                jid: other.into(),
                name: None,
                unread: 0,
                timestamp: 7,
                messages: Vec::new(),
            }],
            Vec::new(),
        );
        let (pending, _, _) = inbox.begin_send(other, "failed", 100);
        let events = inbox.drop_send(other, &pending);
        assert_eq!(upserts(&events)[0].order, 7);
    }

    /// Messages that arrive in the open chat move the read point, so leaving
    /// the chat later keeps them read.
    #[test]
    fn messages_seen_in_the_open_chat_stay_read_after_leaving() {
        let mut inbox = Inbox::default();
        let chat = "111@s.whatsapp.net";
        inbox.apply_messages(vec![message(chat, "a", "one", 1)]);
        inbox.view(Some(chat));
        inbox.apply_messages(vec![message(chat, "b", "two", 2)]);
        inbox.view(Some("222@s.whatsapp.net"));
        let events = inbox.apply_history(
            vec![HistoryChat {
                mute: Default::default(),
                jid: chat.into(),
                name: None,
                unread: 2,
                timestamp: 2,
                messages: Vec::new(),
            }],
            Vec::new(),
        );
        assert_eq!(upserts(&events)[0].unread, 0);
    }

    /// Codex r4103183211: a later history chunk keeps live unread increments.
    #[test]
    fn later_history_chunk_keeps_live_unread() {
        let mut inbox = Inbox::default();
        let chat = "111@s.whatsapp.net";
        let chunk = |unread: u32| HistoryChat {
            mute: Default::default(),
            jid: chat.into(),
            name: None,
            unread,
            timestamp: 1,
            messages: Vec::new(),
        };
        inbox.apply_history(vec![chunk(0)], Vec::new());
        inbox.apply_messages(vec![message(chat, "live", "hi", 5)]);
        let events = inbox.apply_history(vec![chunk(0)], Vec::new());
        assert_eq!(
            upserts(&events)[0].unread,
            1,
            "the live message stays unread"
        );
        let events = inbox.apply_history(vec![chunk(4)], Vec::new());
        assert_eq!(upserts(&events)[0].unread, 4, "a higher server count wins");
    }

    /// Codex r4093606402: a later history chunk keeps the open chat read.
    #[test]
    fn later_history_chunk_keeps_the_open_chat_read() {
        let mut inbox = Inbox::default();
        let chunk = |jid: &str, unread: u32| HistoryChat {
            mute: Default::default(),
            jid: jid.into(),
            name: None,
            unread,
            timestamp: 1,
            messages: Vec::new(),
        };
        let open = "111@s.whatsapp.net";
        let other = "222@s.whatsapp.net";
        inbox.apply_history(vec![chunk(open, 3), chunk(other, 2)], Vec::new());
        inbox.open_chat(open).expect("chat");
        let events = inbox.apply_history(vec![chunk(open, 5), chunk(other, 4)], Vec::new());
        let unread = |id: &str| {
            upserts(&events)
                .into_iter()
                .find(|row| row.id == conversation_id(id))
                .expect("row")
                .unread
        };
        assert_eq!(unread(open), 0, "the open chat stays read");
        assert_eq!(unread(other), 4, "other chats take the server count");
    }

    /// Codex r4093471553: a busy chat must not evict an unresolved send.
    #[test]
    fn history_trim_keeps_pending_and_failed_sends() {
        let mut inbox = Inbox::default();
        let chat = "111@s.whatsapp.net";
        let (pending, _, _) = inbox.begin_send(chat, "in flight", 1);
        let (failed, _, _) = inbox.begin_send(chat, "failed", 2);
        inbox.fail_send(chat, &failed);
        let flood: Vec<WaMessage> = (0..(MESSAGES_PER_CHAT as i64 + 50))
            .map(|n| message(chat, &format!("m{n:04}"), "busy", 10 + n))
            .collect();
        inbox.apply_messages(flood);

        let events = inbox.confirm_send(chat, &pending, "SRV1".into());
        assert!(events.iter().any(|event| matches!(
            event,
            AdapterEvent::MessageReplaced { old_id, .. } if old_id == &pending
        )));
        assert!(
            inbox.retry_send(chat, &failed).is_some(),
            "failed row is retryable"
        );
        let record = inbox.chats.get(chat).expect("chat");
        assert!(record.messages.len() <= MESSAGES_PER_CHAT + 2);
        assert!(
            !record.messages.iter().any(|row| row.id == "m0000"),
            "the oldest history row is evicted"
        );
    }

    fn history_of(jid: &str, timestamp: i64, messages: Vec<WaMessage>) -> HistoryChat {
        HistoryChat {
            mute: Default::default(),
            jid: jid.into(),
            name: None,
            unread: 0,
            timestamp,
            messages,
        }
    }

    /// A chat with fetched pages has a larger cap, not no cap. The oldest
    /// rows go, and the chat does not say "Start of chat" (#539).
    #[test]
    fn fetched_pages_stop_at_their_cap_and_the_end_mark_goes() {
        let mut inbox = Inbox::default();
        let chat = "111@s.whatsapp.net";
        let row = |n: usize| {
            message(
                chat,
                &format!("f{n:05}"),
                "page",
                i64::try_from(n).expect("small"),
            )
        };
        inbox.apply_history(vec![history_of(chat, 5_000, vec![row(5_000)])], Vec::new());
        inbox.apply_fetched(chat, (0..FETCHED_MESSAGES_PER_CHAT - 1).map(row).collect());
        inbox.mark_history_ended(chat);
        assert_eq!(inbox.chats[chat].messages.len(), FETCHED_MESSAGES_PER_CHAT);
        assert!(inbox.chats[chat].history_ended);

        inbox.apply_messages(vec![message(chat, "live", "now", 6_000)]);
        let record = &inbox.chats[chat];
        assert_eq!(record.messages.len(), FETCHED_MESSAGES_PER_CHAT);
        assert_eq!(record.messages[0].id, "f00001", "the oldest row went");
        assert!(!record.history_ended, "the phone has an older row again");
    }

    /// An end mark does not stay when a later page brings older rows (#539).
    #[test]
    fn an_older_fetched_page_clears_the_end_mark() {
        let mut inbox = Inbox::default();
        let chat = "111@s.whatsapp.net";
        inbox.apply_history(
            vec![history_of(chat, 100, vec![message(chat, "new", "hi", 100)])],
            Vec::new(),
        );
        inbox.mark_history_ended(chat);
        inbox.apply_fetched(chat, vec![message(chat, "same", "hi", 100)]);
        assert!(inbox.chats[chat].history_ended, "no older row");
        inbox.apply_fetched(chat, vec![message(chat, "old", "hi", 50)]);
        assert!(!inbox.chats[chat].history_ended);
    }

    /// The groups the user sees first are asked for a name first (#539).
    #[test]
    fn unnamed_groups_come_newest_first() {
        let mut inbox = Inbox::default();
        inbox.apply_history(
            vec![
                history_of("1@g.us", 10, Vec::new()),
                history_of("2@g.us", 30, Vec::new()),
                history_of("3@g.us", 30, Vec::new()),
                history_of("4@g.us", 20, Vec::new()),
            ],
            Vec::new(),
        );
        assert_eq!(
            inbox.unnamed_groups(),
            ["2@g.us", "3@g.us", "4@g.us", "1@g.us"]
        );
    }

    #[test]
    fn a_fetched_page_and_a_live_message_leave_no_gap() {
        let mut inbox = Inbox::default();
        let chat = "111@s.whatsapp.net";
        let window: Vec<WaMessage> = (0..MESSAGES_PER_CHAT)
            .map(|n| {
                message(
                    chat,
                    &format!("w{n:04}"),
                    "cached",
                    1_000 + i64::try_from(n).expect("small"),
                )
            })
            .collect();
        inbox.apply_history(
            vec![HistoryChat {
                mute: Default::default(),
                jid: chat.into(),
                name: None,
                unread: 0,
                timestamp: 1_000,
                messages: window.clone(),
            }],
            Vec::new(),
        );
        let fetched: Vec<WaMessage> = (0..OPEN_CHAT_MESSAGES)
            .map(|n| {
                message(
                    chat,
                    &format!("f{n:04}"),
                    "page",
                    i64::try_from(n).expect("small"),
                )
            })
            .collect();
        inbox.apply_fetched(chat, fetched.clone());
        let live_at = 1_000 + i64::try_from(MESSAGES_PER_CHAT).expect("small");
        inbox.apply_messages(vec![message(chat, "live", "now", live_at)]);

        let mut expected: Vec<String> = fetched.iter().map(|row| row.id.clone()).collect();
        expected.extend(window.iter().map(|row| row.id.clone()));
        expected.push("live".to_string());
        assert_same_thread(&scrolled_thread(&inbox, chat), &expected);
    }

    fn scrolled_thread(inbox: &Inbox, chat: &str) -> Vec<String> {
        let newest = inbox.chats[chat]
            .messages
            .last()
            .expect("the chat has a row")
            .id
            .clone();
        let mut before = newest.clone();
        let mut pages = Vec::new();
        let mut reached = false;
        for _ in 0..32 {
            let page = inbox.older_decision(chat, &before, OPEN_CHAT_MESSAGES);
            if page.events.is_empty() {
                assert!(
                    !page.ended && page.anchor.as_ref().is_some_and(|row| row.id == before),
                    "scrolling to {before} ends the chat"
                );
                reached = true;
                break;
            }
            let ids: Vec<String> = page
                .events
                .iter()
                .map(|event| match event {
                    AdapterEvent::MessageReceived { message } => message.id.clone(),
                    other => panic!("older page is not a message: {other:?}"),
                })
                .collect();
            before = ids[0].clone();
            let more = page.more_cached;
            pages.push(ids);
            if !more {
                let tail = inbox.older_decision(chat, &before, OPEN_CHAT_MESSAGES);
                assert!(
                    tail.events.is_empty() && !tail.ended && tail.anchor.is_some(),
                    "the oldest cached row must ask the phone"
                );
                reached = true;
                break;
            }
        }
        assert!(reached, "the scroll did not reach the oldest row");
        let mut ids: Vec<String> = pages.into_iter().rev().flatten().collect();
        ids.push(newest);
        ids
    }

    fn assert_same_thread(scrolled: &[String], expected: &[String]) {
        let missing: Vec<&String> = expected
            .iter()
            .filter(|id| !scrolled.contains(id))
            .collect();
        assert!(
            missing.is_empty() && scrolled == expected,
            "scrolling skips {missing:?}; got {} ids, want {}",
            scrolled.len(),
            expected.len()
        );
    }

    #[test]
    fn ten_live_messages_after_a_fetch_keep_the_thread_whole() {
        let mut inbox = Inbox::default();
        let chat = "111@s.whatsapp.net";
        let window_ids: Vec<String> = (0..MESSAGES_PER_CHAT).map(|n| format!("w{n:04}")).collect();
        let window: Vec<WaMessage> = window_ids
            .iter()
            .enumerate()
            .map(|(n, id)| message(chat, id, "cached", 1_000 + i64::try_from(n).expect("small")))
            .collect();
        inbox.apply_history(
            vec![HistoryChat {
                mute: Default::default(),
                jid: chat.into(),
                name: None,
                unread: 0,
                timestamp: 1_000,
                messages: window,
            }],
            Vec::new(),
        );
        let fetched_ids: Vec<String> = (0..OPEN_CHAT_MESSAGES)
            .map(|n| format!("f{n:04}"))
            .collect();
        let fetched: Vec<WaMessage> = fetched_ids
            .iter()
            .enumerate()
            .map(|(n, id)| message(chat, id, "page", i64::try_from(n).expect("small")))
            .collect();
        inbox.apply_fetched(chat, fetched);
        let live_at = 1_000 + i64::try_from(MESSAGES_PER_CHAT).expect("small");
        let live_ids: Vec<String> = (0..10).map(|n| format!("live{n:02}")).collect();
        inbox.apply_messages(
            live_ids
                .iter()
                .enumerate()
                .map(|(n, id)| message(chat, id, "now", live_at + i64::try_from(n).expect("small")))
                .collect(),
        );

        let mut expected = fetched_ids;
        expected.extend(window_ids);
        expected.extend(live_ids);
        assert_same_thread(&scrolled_thread(&inbox, chat), &expected);
    }

    #[test]
    fn a_pending_send_that_sorts_first_stays_against_the_fetched_page() {
        let mut inbox = Inbox::default();
        let chat = "111@s.whatsapp.net";
        let kept = MESSAGES_PER_CHAT - 1;
        let window_ids: Vec<String> = (0..kept).map(|n| format!("w{n:04}")).collect();
        let window: Vec<WaMessage> = window_ids
            .iter()
            .enumerate()
            .map(|(n, id)| message(chat, id, "cached", 1_000 + i64::try_from(n).expect("small")))
            .collect();
        inbox.apply_history(
            vec![HistoryChat {
                mute: Default::default(),
                jid: chat.into(),
                name: None,
                unread: 0,
                timestamp: 1_000,
                messages: window,
            }],
            Vec::new(),
        );
        let (pending, _, _) = inbox.begin_send(chat, "local", 999);
        let fetched_ids: Vec<String> = (0..OPEN_CHAT_MESSAGES)
            .map(|n| format!("f{n:04}"))
            .collect();
        inbox.apply_fetched(
            chat,
            fetched_ids
                .iter()
                .enumerate()
                .map(|(n, id)| message(chat, id, "page", i64::try_from(n).expect("small")))
                .collect(),
        );
        let live_at = 1_000 + i64::try_from(kept).expect("small");
        let live_ids: Vec<String> = (0..10).map(|n| format!("live{n:02}")).collect();
        inbox.apply_messages(
            live_ids
                .iter()
                .enumerate()
                .map(|(n, id)| message(chat, id, "now", live_at + i64::try_from(n).expect("small")))
                .collect(),
        );

        let mut expected = fetched_ids;
        expected.push(pending);
        expected.extend(window_ids);
        expected.extend(live_ids);
        assert_same_thread(&scrolled_thread(&inbox, chat), &expected);
    }

    /// A history chunk that arrives newest-first is not a page the user
    /// asked for. The cache keeps at most [`MESSAGES_PER_CHAT`] rows.
    #[test]
    fn descending_history_stays_within_the_message_cap() {
        let mut inbox = Inbox::default();
        let chat = "111@s.whatsapp.net";
        let total = MESSAGES_PER_CHAT + 100;
        let messages: Vec<WaMessage> = (0..total)
            .rev()
            .map(|n| {
                message(
                    chat,
                    &format!("h{n:04}"),
                    "history",
                    i64::try_from(n).expect("small"),
                )
            })
            .collect();
        inbox.apply_history(
            vec![HistoryChat {
                mute: Default::default(),
                jid: chat.into(),
                name: None,
                unread: 0,
                timestamp: i64::try_from(total).expect("small"),
                messages,
            }],
            Vec::new(),
        );
        let record = inbox.chats.get(chat).expect("chat");
        assert!(
            record.messages.len() <= MESSAGES_PER_CHAT,
            "got {} rows",
            record.messages.len()
        );
        let newest = total - 1;
        assert!(
            record
                .messages
                .iter()
                .any(|row| row.id == format!("h{newest:04}")),
            "the newest row stays"
        );
        let oldest_kept = i64::try_from(total - MESSAGES_PER_CHAT).expect("small");
        assert!(
            record
                .messages
                .iter()
                .all(|row| row.timestamp >= oldest_kept),
            "the cap keeps the newest rows"
        );
    }

    #[test]
    fn conversation_ids_round_trip_and_reject_placeholders() {
        assert_eq!(
            parse_conversation_id(&conversation_id("111@s.whatsapp.net")),
            Some("111@s.whatsapp.net")
        );
        assert_eq!(parse_conversation_id("whatsapp:placeholder"), None);
        assert_eq!(parse_conversation_id("telegram:1"), None);
        assert_eq!(parse_conversation_id("whatsapp:@g.us"), None);
        assert_eq!(parse_conversation_id("whatsapp:1 2@g.us"), None);
    }

    #[test]
    fn status_broadcast_and_channels_stay_out() {
        let mut inbox = Inbox::default();
        let events = inbox.apply_messages(vec![
            message("status@broadcast", "s", "story", 1),
            message("123@newsletter", "n", "channel", 1),
            message("1@broadcast", "b", "list", 1),
        ]);
        assert!(events.is_empty());
        assert!(inbox.chat_page().is_empty());
    }

    /// Codex r4103855629: chats past the first page stay reachable.
    #[test]
    fn chat_list_pages_past_the_first_page() {
        let mut inbox = Inbox::default();
        let total = CHAT_PAGE * 2 + 50;
        let chats: Vec<HistoryChat> = (0..total)
            .map(|n| HistoryChat {
                mute: Default::default(),
                jid: format!("{n}@s.whatsapp.net"),
                name: None,
                unread: 0,
                timestamp: i64::try_from(n).expect("small"),
                messages: Vec::new(),
            })
            .collect();
        inbox.apply_history(chats, Vec::new());
        let mut seen = std::collections::HashSet::new();
        let first = inbox.chat_page();
        assert_eq!(first.len(), CHAT_PAGE);
        assert_eq!(
            upserts(&first)[0].id,
            format!("whatsapp:{}@s.whatsapp.net", total - 1),
            "newest first"
        );
        seen.extend(upserts(&first).iter().map(|row| row.id.clone()));
        let second = inbox.next_chat_page();
        assert_eq!(second.len(), CHAT_PAGE);
        seen.extend(upserts(&second).iter().map(|row| row.id.clone()));
        let third = inbox.next_chat_page();
        assert_eq!(third.len(), 50);
        seen.extend(upserts(&third).iter().map(|row| row.id.clone()));
        assert_eq!(seen.len(), total, "every chat is listed once");
        assert!(inbox.next_chat_page().is_empty(), "after the last page");
        assert_eq!(inbox.chat_page().len(), CHAT_PAGE, "the first page again");
    }

    #[test]
    fn clear_removes_every_chat() {
        let mut inbox = Inbox::default();
        inbox.apply_messages(vec![message("1@s.whatsapp.net", "a", "x", 1)]);
        let events = inbox.clear();
        assert_eq!(
            events,
            vec![AdapterEvent::ConversationRemoved {
                protocol: ProtocolId::WhatsApp,
                id: "whatsapp:1@s.whatsapp.net".into(),
            }]
        );
        assert!(inbox.chat_page().is_empty());
    }
}
