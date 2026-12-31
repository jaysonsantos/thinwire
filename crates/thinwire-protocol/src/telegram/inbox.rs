//! Telegram chat list and message mapping. No TDLib types and no UI calls.
//!
//! The live client translates TDLib updates into these records on the worker.
//! Default builds test the same rules without linking TDLib. The worker is
//! feature-gated, so the lib build allows this module to look unused.

#![cfg_attr(not(feature = "telegram-tdlib"), allow(dead_code))]

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use super::status_text::OLDER_NOT_LOADED;
use crate::adapter::{
    ChatMessage, ChatTopic, Conversation, Delivery, MessageTopic, ProtocolId, User, UserId,
};

/// Page size passed to TDLib `loadChats` for the main list.
pub(super) const MAIN_CHAT_LIMIT: i32 = 30;

/// Page size passed to TDLib `getChatHistory`.
pub(super) const HISTORY_LIMIT: i32 = 40;

/// Page size for older messages (scroll up in a chat).
pub(super) const OLDER_PAGE_LIMIT: i32 = 50;

/// A newest page with fewer messages than [`HISTORY_LIMIT`]. TDLib can
/// answer the first call with only its cached last message, so the worker
/// asks again.
pub(super) fn short_newest_page(len: usize) -> bool {
    len < usize::try_from(HISTORY_LIMIT).unwrap_or(usize::MAX)
}

/// Page size passed to TDLib `getForumTopics`. The server allows at most 100.
pub(super) const TOPIC_PAGE_LIMIT: i32 = 100;

/// Most pages of forum topics one load will ask for. Twenty pages is 2000
/// topics. A stuck offset stops sooner.
pub(super) const TOPIC_PAGE_CAP: u32 = 20;

/// The wait after the first failed load of a topic list.
pub(super) const TOPIC_RETRY_FIRST: Duration = Duration::from_secs(30);

/// The longest wait before a failed topic list loads again.
pub(super) const TOPIC_RETRY_MAX: Duration = Duration::from_secs(10 * 60);

/// TDLib uses 404 when `loadChats` has already reached the end of the list.
pub(super) const END_OF_CHAT_LIST: i32 = 404;

const PREVIEW_CHARS: usize = 80;

/// Who sent a message, without display strings or phone numbers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MessageParty {
    User(i64),
    Chat(i64),
}

impl MessageParty {
    /// The id of the person: the id of the chat with that user, or of the
    /// chat that sends. A private chat has the id of its user in TDLib.
    #[must_use]
    pub(super) fn id(self) -> UserId {
        let (Self::User(id) | Self::Chat(id)) = self;
        UserId::new(conversation_id(id))
    }
}

/// Plain-text view of a TDLib message. Media becomes a short label.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct InboxMessage {
    pub chat_id: i64,
    pub message_id: i64,
    pub outgoing: bool,
    pub party: MessageParty,
    pub body: String,
    pub delivery: Delivery,
    pub sent_at: i64,
    pub topic: Option<crate::MessageTopic>,
    /// TDLib `contains_unread_mention`: a mention of this account, or a
    /// reply to its message, that is not read.
    pub mentions_me: bool,
}

/// What the shell should do after a chat-list mutation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ChatEffect {
    Upsert(Conversation),
    Remove(String),
}

/// TDLib notification scope of a chat. A chat that uses the default mute
/// setting follows its scope (#32).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub(super) enum MuteScope {
    #[default]
    Private,
    Group,
    Channel,
}

/// The mute setting of one chat, from TDLib `chatNotificationSettings`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ChatMute {
    /// Follow the scope setting.
    pub use_default: bool,
    /// Seconds left of the mute. Zero is not muted.
    pub mute_for: i32,
    /// Follow the scope setting for mentions.
    pub use_default_mentions: bool,
    /// TDLib `disable_mention_notifications`: a mention follows the mute
    /// (#502).
    pub mentions_off: bool,
}

/// The mute setting of a scope, from TDLib `scopeNotificationSettings`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) struct ScopeMute {
    pub muted: bool,
    /// TDLib `disable_mention_notifications`.
    pub mentions_off: bool,
}

impl Default for ChatMute {
    fn default() -> Self {
        Self {
            use_default: true,
            mute_for: 0,
            use_default_mentions: true,
            mentions_off: false,
        }
    }
}

/// Fields TDLib gives for a new chat.
#[derive(Debug, Clone, Copy)]
pub(super) struct ChatSeed<'a> {
    pub title: &'a str,
    pub order: i64,
    pub unread: i32,
    pub preview: &'a str,
    pub participant: &'a str,
    pub last_at: i64,
    pub is_group: bool,
    pub scope: MuteScope,
    pub mute: ChatMute,
    pub has_topics: bool,
    /// The bot or the supergroup that decides `has_topics`, so a later
    /// update of it can set the flag.
    pub peer: Option<TopicOwner>,
    /// TDLib file id of `chat.photo.small`. Empty when the chat has no photo.
    pub photo_file_id: Option<i32>,
    /// `accent_color_id` in palette 0–6.
    pub accent: u8,
    /// `chat.last_read_outbox_message_id`. Zero when nothing outgoing is read.
    pub last_read_outbox: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ChatRecord {
    title: String,
    order: i64,
    unread: u32,
    preview: String,
    participant: String,
    last_at: i64,
    is_group: bool,
    scope: MuteScope,
    mute: ChatMute,
    has_topics: bool,
    peer: Option<TopicOwner>,
    photo_file_id: Option<i32>,
    accent: u8,
    last_read_outbox: i64,
}

/// What decides that a chat has topics. User ids and supergroup ids are
/// different number spaces, so the kind is part of the key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum TopicOwner {
    /// The bot user of a private chat (`userTypeBot.has_topics`).
    Bot(i64),
    /// The supergroup of a group chat (`supergroup.is_forum`).
    Forum(i64),
}

/// Main-list chats keyed by TDLib chat id. `order == 0` is not listed.
#[derive(Debug, Default)]
pub(super) struct ChatDirectory {
    chats: HashMap<i64, ChatRecord>,
    /// The settings of each scope (`updateScopeNotificationSettings`).
    scopes: HashMap<MuteScope, ScopeMute>,
    /// Bots and forum supergroups whose chats have topics.
    topic_owners: std::collections::HashSet<TopicOwner>,
}

impl ChatDirectory {
    pub(super) fn new() -> Self {
        Self::default()
    }

    /// The mute that acts for a chat of `scope`: each setting is its own, or
    /// the one of the scope.
    fn mute_in(scope: ScopeMute, chat: &ChatRecord) -> ScopeMute {
        ScopeMute {
            muted: if chat.mute.use_default {
                scope.muted
            } else {
                chat.mute.mute_for > 0
            },
            mentions_off: if chat.mute.use_default_mentions {
                scope.mentions_off
            } else {
                chat.mute.mentions_off
            },
        }
    }

    fn row(&self, chat_id: i64, chat: &ChatRecord) -> Conversation {
        let scope = self.scopes.get(&chat.scope).copied().unwrap_or_default();
        conversation_from(chat_id, chat, Self::mute_in(scope, chat))
    }

    /// New mute setting of one chat (`updateChatNotificationSettings`).
    pub(super) fn set_mute(&mut self, chat_id: i64, mute: ChatMute) -> Option<ChatEffect> {
        let previous = self.ensure(chat_id).order;
        if let Some(chat) = self.chats.get_mut(&chat_id) {
            chat.mute = mute;
        }
        self.effect(chat_id, Some(previous))
    }

    /// New mute setting of a scope. Every listed chat of that scope that
    /// changes with it gets a new row.
    pub(super) fn set_scope_mute(&mut self, scope: MuteScope, mute: ScopeMute) -> Vec<ChatEffect> {
        let old = self.scopes.insert(scope, mute).unwrap_or_default();
        let mut rows: Vec<Conversation> = self
            .chats
            .iter()
            .filter(|(_, chat)| {
                chat.order > 0
                    && chat.scope == scope
                    && Self::mute_in(old, chat) != Self::mute_in(mute, chat)
            })
            .map(|(chat_id, chat)| self.row(*chat_id, chat))
            .collect();
        rows.sort_by(|a, b| a.id.cmp(&b.id));
        rows.into_iter().map(ChatEffect::Upsert).collect()
    }

    pub(super) fn title(&self, chat_id: i64) -> Option<&str> {
        self.chats.get(&chat_id).map(|chat| chat.title.as_str())
    }

    /// Chats currently in the main list. Used to flush updates that arrived
    /// before authorization without showing them early.
    pub(super) fn listed(&self) -> Vec<Conversation> {
        let mut rows: Vec<Conversation> = self
            .chats
            .iter()
            .filter(|(_, chat)| chat.order > 0)
            .map(|(chat_id, chat)| self.row(*chat_id, chat))
            .collect();
        rows.sort_by_key(|row| (std::cmp::Reverse(row.order), row.id.clone()));
        rows
    }

    /// Insert or replace a chat. Listed only when `order` is positive.
    pub(super) fn upsert(&mut self, chat_id: i64, seed: ChatSeed<'_>) -> Option<ChatEffect> {
        let previous = self.chats.get(&chat_id).map(|chat| chat.order);
        let last_read_outbox = seed.last_read_outbox.max(self.last_read_outbox(chat_id));
        self.chats.insert(
            chat_id,
            ChatRecord {
                title: fallback_title(seed.title),
                order: seed.order,
                unread: unread_count(seed.unread),
                preview: one_line_preview(seed.preview),
                participant: fallback_title(seed.participant),
                last_at: seed.last_at,
                is_group: seed.is_group,
                scope: seed.scope,
                mute: seed.mute,
                has_topics: seed.has_topics,
                peer: seed.peer,
                photo_file_id: seed.photo_file_id,
                accent: seed.accent,
                last_read_outbox,
            },
        );
        self.effect(chat_id, previous)
    }

    /// `chat.last_read_outbox_message_id`, or zero when this chat is unknown.
    pub(super) fn last_read_outbox(&self, chat_id: i64) -> i64 {
        self.chats
            .get(&chat_id)
            .map(|chat| chat.last_read_outbox)
            .unwrap_or(0)
    }

    /// Raise the read cursor. A lower id does not move it back.
    /// `true` when the stored id changed.
    pub(super) fn note_outbox_read(&mut self, chat_id: i64, last_read: i64) -> bool {
        let current = self.ensure(chat_id).last_read_outbox;
        if last_read <= current {
            return false;
        }
        if let Some(chat) = self.chats.get_mut(&chat_id) {
            chat.last_read_outbox = last_read;
        }
        true
    }

    /// This bot or supergroup has topics. Its chats follow.
    pub(super) fn owner_has_topics(&self, owner: TopicOwner) -> bool {
        self.topic_owners.contains(&owner)
    }

    /// A forum supergroup, or a private chat with a bot that has topics.
    pub(super) fn has_topics(&self, chat_id: i64) -> bool {
        self.chats.get(&chat_id).is_some_and(|chat| chat.has_topics)
    }

    /// Main-list chats that have topics, in id order. The worker loads their
    /// topic rows with the chat list, so a badge and a mute are known before
    /// the user opens the forum.
    pub(super) fn listed_topic_chats(&self) -> Vec<i64> {
        let mut ids: Vec<i64> = self
            .chats
            .iter()
            .filter(|(_, chat)| chat.order > 0 && chat.has_topics)
            .map(|(id, _)| *id)
            .collect();
        ids.sort_unstable();
        ids
    }

    /// A bot or a supergroup gained or lost topics. Its chats follow.
    pub(super) fn note_topic_owner(
        &mut self,
        owner: TopicOwner,
        has_topics: bool,
    ) -> Vec<ChatEffect> {
        let changed = if has_topics {
            self.topic_owners.insert(owner)
        } else {
            self.topic_owners.remove(&owner)
        };
        if !changed {
            return Vec::new();
        }
        let ids: Vec<i64> = self
            .chats
            .iter()
            .filter(|(_, chat)| chat.peer == Some(owner))
            .map(|(id, _)| *id)
            .collect();
        ids.into_iter()
            .filter_map(|id| {
                if let Some(chat) = self.chats.get_mut(&id) {
                    chat.has_topics = has_topics;
                }
                let previous = self.chats.get(&id).map(|chat| chat.order);
                self.effect(id, previous)
            })
            .collect()
    }

    pub(super) fn set_title(&mut self, chat_id: i64, title: &str) -> Option<ChatEffect> {
        let previous = self.ensure(chat_id).order;
        if let Some(chat) = self.chats.get_mut(&chat_id) {
            let title = fallback_title(title);
            if chat.participant == chat.title || chat.participant == "Chat" {
                chat.participant.clone_from(&title);
            }
            chat.title = title;
        }
        self.effect(chat_id, Some(previous))
    }

    pub(super) fn set_main_order(&mut self, chat_id: i64, order: i64) -> Option<ChatEffect> {
        let previous = self.ensure(chat_id).order;
        if let Some(chat) = self.chats.get_mut(&chat_id) {
            chat.order = order;
        }
        self.effect(chat_id, Some(previous))
    }

    /// Main-list position from an update that carries the full position list
    /// (for example `updateChatLastMessage`). `None` means the chat left the
    /// main list, for example it was archived: its order drops to zero, so it
    /// leaves the inbox.
    pub(super) fn set_main_position(
        &mut self,
        chat_id: i64,
        main_order: Option<i64>,
    ) -> Option<ChatEffect> {
        self.set_main_order(chat_id, main_order.unwrap_or(0))
    }

    pub(super) fn set_unread(&mut self, chat_id: i64, unread: i32) -> Option<ChatEffect> {
        let previous = self.ensure(chat_id).order;
        if let Some(chat) = self.chats.get_mut(&chat_id) {
            chat.unread = unread_count(unread);
        }
        self.effect(chat_id, Some(previous))
    }

    /// `updateChatPhoto`. The cached file id is dropped first, then the new
    /// small-photo id is stored. `None` means the chat has no photo.
    pub(super) fn set_photo(&mut self, chat_id: i64, file_id: Option<i32>) -> Option<ChatEffect> {
        let previous = self.ensure(chat_id).order;
        self.drop_photo_file(chat_id);
        if let Some(file_id) = file_id
            && let Some(chat) = self.chats.get_mut(&chat_id)
        {
            chat.photo_file_id = Some(file_id);
        }
        self.effect(chat_id, Some(previous))
    }

    /// The file id remembered for this chat, if it has a photo.
    /// The unit test reads the cache. Live code publishes it on the row.
    #[cfg(test)]
    pub(super) fn photo_file_id(&self, chat_id: i64) -> Option<i32> {
        self.chats.get(&chat_id).and_then(|chat| chat.photo_file_id)
    }

    fn drop_photo_file(&mut self, chat_id: i64) {
        if let Some(chat) = self.chats.get_mut(&chat_id) {
            chat.photo_file_id = None;
        }
    }

    /// `updateChatAccentColors`. The photo file id stays.
    pub(super) fn set_accent(&mut self, chat_id: i64, accent_color_id: i32) -> Option<ChatEffect> {
        let previous = self.ensure(chat_id).order;
        if let Some(chat) = self.chats.get_mut(&chat_id) {
            chat.accent = crate::media::ChatAvatar::accent_index(accent_color_id);
        }
        self.effect(chat_id, Some(previous))
    }

    /// New last message. `at` is Unix seconds; zero clears the time.
    pub(super) fn set_preview(
        &mut self,
        chat_id: i64,
        preview: &str,
        at: i64,
    ) -> Option<ChatEffect> {
        let previous = self.ensure(chat_id).order;
        if let Some(chat) = self.chats.get_mut(&chat_id) {
            chat.preview = one_line_preview(preview);
            chat.last_at = at;
        }
        self.effect(chat_id, Some(previous))
    }

    fn ensure(&mut self, chat_id: i64) -> &ChatRecord {
        self.chats.entry(chat_id).or_insert_with(|| ChatRecord {
            title: "Chat".into(),
            order: 0,
            unread: 0,
            preview: String::new(),
            participant: "Chat".into(),
            last_at: 0,
            is_group: false,
            scope: MuteScope::default(),
            mute: ChatMute::default(),
            has_topics: false,
            peer: None,
            photo_file_id: None,
            accent: 0,
            last_read_outbox: 0,
        })
    }

    fn effect(&self, chat_id: i64, previous_order: Option<i64>) -> Option<ChatEffect> {
        let chat = self.chats.get(&chat_id)?;
        let was_listed = previous_order.is_some_and(|order| order > 0);
        if chat.order > 0 {
            return Some(ChatEffect::Upsert(self.row(chat_id, chat)));
        }
        if was_listed {
            return Some(ChatEffect::Remove(conversation_id(chat_id)));
        }
        None
    }
}

/// Display names learned from TDLib user updates. Phone numbers are never stored.
#[derive(Debug, Default)]
pub(super) struct NameBook {
    users: HashMap<i64, String>,
    /// The small profile photo (file id) and the accent of each user, for
    /// the picture beside the messages of a group (2026-12-10).
    pictures: HashMap<i64, (Option<i32>, u8)>,
    /// The users that the app got as an [`AdapterEvent::User`].
    /// Shared: a mapped message reads the book and marks its user.
    sent: Mutex<HashSet<i64>>,
}

impl NameBook {
    pub(super) fn new() -> Self {
        Self {
            users: HashMap::new(),
            pictures: HashMap::new(),
            sent: Mutex::default(),
        }
    }

    /// The profile photo and the accent color of a user (`updateUser`).
    pub(super) fn remember_picture(&mut self, user_id: i64, file_id: Option<i32>, accent: u8) {
        self.pictures.insert(user_id, (file_id, accent));
    }

    /// What the app shows about a user: the name and the picture, with no
    /// download state.
    pub(super) fn user(&self, user_id: i64) -> User {
        let mut user = User::named(MessageParty::User(user_id).id(), self.user_label(user_id));
        if let Some((file_id, accent)) = self.pictures.get(&user_id) {
            user.avatar.file_id = *file_id;
            user.avatar.accent = *accent;
        }
        user
    }

    /// The app gets this user now.
    pub(super) fn mark_sent(&self, user_id: i64) {
        self.sent
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(user_id);
    }

    /// The app has this user, so a change must go out too.
    pub(super) fn was_sent(&self, user_id: i64) -> bool {
        self.sent
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(&user_id)
    }

    pub(super) fn remember_user(&mut self, user_id: i64, first_name: &str, last_name: &str) {
        let name = format!("{first_name} {last_name}");
        let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
        if name.is_empty() {
            return;
        }
        self.users.insert(user_id, name);
    }

    pub(super) fn user_label(&self, user_id: i64) -> String {
        self.users
            .get(&user_id)
            .cloned()
            .unwrap_or_else(|| "Telegram user".into())
    }
}

#[must_use]
pub fn conversation_id(chat_id: i64) -> String {
    format!("telegram:{chat_id}")
}

#[must_use]
pub fn parse_telegram_chat_id(conversation_id: &str) -> Option<i64> {
    let rest = conversation_id.strip_prefix("telegram:")?;
    if rest.is_empty() || rest.starts_with('+') {
        return None;
    }
    rest.parse().ok()
}

/// Chat id from `ViewChat`. `None` means the user left, or the id is not a
/// Telegram chat, so live `viewMessages` must not keep the previous chat.
#[must_use]
pub(super) fn viewed_chat_id(conversation_id: Option<&str>) -> Option<i64> {
    conversation_id.and_then(parse_telegram_chat_id)
}

/// A live message is marked viewed only when `ViewChat` still names its chat.
#[must_use]
pub(super) fn live_message_to_view(
    open_chat: Option<i64>,
    chat_id: i64,
    message_id: i64,
) -> Option<(i64, i64)> {
    (open_chat == Some(chat_id)).then_some((chat_id, message_id))
}

/// History calls `viewMessages` only when this page's chat is still the one
/// the user looks at, and no topic is open. The shared cell is what counts:
/// `open_chat` on the worker is still the previous `ViewChat` while that
/// command sits behind an in-flight `OpenChat`. A topic click publishes the
/// same chat id with a topic, and a chat-wide page must not mark that read.
#[must_use]
pub(super) fn should_mark_history_viewed(
    viewed: Option<i64>,
    viewed_topic: Option<MessageTopic>,
    chat_id: i64,
) -> bool {
    viewed == Some(chat_id) && viewed_topic.is_none()
}

/// Where the next `getForumTopics` page starts, and how many rows are in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct TopicListCursor {
    pub offset_date: i32,
    pub offset_message_id: i64,
    pub offset_forum_topic_id: i32,
    pub seen: i32,
    pub pages: u32,
}

impl TopicListCursor {
    pub(super) const fn start() -> Self {
        Self {
            offset_date: 0,
            offset_message_id: 0,
            offset_forum_topic_id: 0,
            seen: 0,
            pages: 0,
        }
    }

    /// The next page, or `None` when this page ends the list.
    ///
    /// The list ends when the page is empty, `seen` reaches `total`, the
    /// next offset does not move, or [`TOPIC_PAGE_CAP`] pages are in.
    #[must_use]
    pub(super) fn advance(
        self,
        count: i32,
        total: i32,
        next_offset_date: i32,
        next_offset_message_id: i64,
        next_offset_forum_topic_id: i32,
    ) -> Option<Self> {
        let seen = self.seen.saturating_add(count);
        let pages = self.pages.saturating_add(1);
        if count == 0 || seen >= total || pages >= TOPIC_PAGE_CAP {
            return None;
        }
        let stuck = next_offset_date == self.offset_date
            && next_offset_message_id == self.offset_message_id
            && next_offset_forum_topic_id == self.offset_forum_topic_id;
        if stuck {
            return None;
        }
        Some(Self {
            offset_date: next_offset_date,
            offset_message_id: next_offset_message_id,
            offset_forum_topic_id: next_offset_forum_topic_id,
            seen,
            pages,
        })
    }
}

/// Store one forum topic. A topic that was not loaded yet is inserted.
/// A later row replaces unread and the last-message time.
///
/// `false` only when the row is not a forum topic this cache can store.
/// An identical row is stored again and returns true, so the caller still
/// tells the core.
#[must_use]
pub(super) fn cache_topic(topics: &mut HashMap<(i64, i32), ChatTopic>, row: &ChatTopic) -> bool {
    let MessageTopic::Forum(id) = row.topic else {
        return false;
    };
    let Ok(forum_topic_id) = i32::try_from(id) else {
        return false;
    };
    let Some(chat_id) = parse_telegram_chat_id(&row.conversation_id) else {
        return false;
    };
    topics.insert((chat_id, forum_topic_id), row.clone());
    true
}

/// Drop the cached topics of a chat that left the list.
///
/// The core drops those rows with the conversation. Leaving them here would
/// make the next live message skip `getForumTopic`, and the core would not
/// see the row. The whole map also dies with the worker, which is how an
/// account end clears it.
pub(super) fn forget_chat_topics(
    topics: &mut HashMap<(i64, i32), ChatTopic>,
    topic_lists: &mut TopicLists,
    chat_id: i64,
) {
    topics.retain(|(id, _), _| *id != chat_id);
    topic_lists.forget(chat_id);
}

/// The topic lists of the main-list forums: the lists that loaded, the time
/// when a failed list can load again, and the read mark of each topic that
/// a list load or `getForumTopic` gave.
///
/// The worker asks for the due lists after each update. A failed load waits
/// [`TOPIC_RETRY_FIRST`], and each failure after it doubles the wait up to
/// [`TOPIC_RETRY_MAX`]. With no wait, a forum that always fails costs one
/// server round trip for each update, and all later updates wait for it: a
/// sent message stays on "Sending…" and an edit does not show.
///
/// TDLib sends `updateForumTopic` for each topic of each forum at start. A
/// topic with the same read mark needs no new fetch: its unread count is
/// still the one of the last fetch.
#[derive(Debug, Default)]
pub(super) struct TopicLists {
    loaded: HashSet<i64>,
    retry: HashMap<i64, TopicRetry>,
    /// `last_read_inbox_message_id` of each fetched topic.
    reads: HashMap<(i64, i32), i64>,
}

#[derive(Debug, Clone, Copy)]
struct TopicRetry {
    at: Instant,
    wait: Duration,
}

impl TopicLists {
    /// The chats of `listed` that have no list and no wait, in the order of
    /// `listed`. A chat that is not in `listed` is forgotten first.
    pub(super) fn due(&mut self, listed: &[i64], now: Instant) -> Vec<i64> {
        let keep: HashSet<i64> = listed.iter().copied().collect();
        self.loaded.retain(|id| keep.contains(id));
        self.retry.retain(|id, _| keep.contains(id));
        self.reads.retain(|(id, _), _| keep.contains(id));
        listed
            .iter()
            .copied()
            .filter(|id| {
                !self.loaded.contains(id) && self.retry.get(id).is_none_or(|retry| retry.at <= now)
            })
            .collect()
    }

    /// The list of `chat_id` loaded. No later pass asks for it.
    pub(super) fn loaded(&mut self, chat_id: i64) {
        self.retry.remove(&chat_id);
        self.loaded.insert(chat_id);
    }

    /// The load of `chat_id` failed at `now`. It is due again after the wait.
    pub(super) fn failed(&mut self, chat_id: i64, now: Instant) {
        let wait = self.retry.get(&chat_id).map_or(TOPIC_RETRY_FIRST, |retry| {
            retry.wait.saturating_mul(2).min(TOPIC_RETRY_MAX)
        });
        self.retry.insert(
            chat_id,
            TopicRetry {
                at: now + wait,
                wait,
            },
        );
    }

    /// The chat left the list. When it comes back, its list loads again.
    pub(super) fn forget(&mut self, chat_id: i64) {
        self.loaded.remove(&chat_id);
        self.retry.remove(&chat_id);
        self.reads.retain(|(id, _), _| *id != chat_id);
    }

    /// The list of `chat_id` loaded, so a topic that is not known is new.
    pub(super) fn is_loaded(&self, chat_id: i64) -> bool {
        self.loaded.contains(&chat_id)
    }

    /// A fetch gave this read mark for the topic.
    pub(super) fn note_read(&mut self, chat_id: i64, forum_topic_id: i32, last_read: i64) {
        self.reads.insert((chat_id, forum_topic_id), last_read);
    }

    /// `true` when an `updateForumTopic` with this read mark needs
    /// `getForumTopic`: the read mark moved, so the unread count changed, or
    /// the topic is new in a forum whose list loaded. A topic of a forum
    /// with no list waits for the list load.
    pub(super) fn needs_fetch(&self, chat_id: i64, forum_topic_id: i32, last_read: i64) -> bool {
        match self.reads.get(&(chat_id, forum_topic_id)) {
            Some(known) => *known != last_read,
            None => self.is_loaded(chat_id),
        }
    }
}

/// The chat the user looks at, shared by the UI thread and the TDLib worker.
///
/// `view_chat` publishes here before the worker can leave `getChatHistory`.
/// The worker applies the same `view_seq` when it handles `ViewChat`, and
/// clears the cell when the session closes. A newer publish wins, so a blur
/// queued behind `OpenChat` is not undone by the older command.
#[derive(Clone, Debug)]
pub(super) struct ViewedChat {
    inner: Arc<Mutex<ViewedInner>>,
}

#[derive(Debug)]
struct ViewedInner {
    view_seq: u64,
    chat: Option<i64>,
    topic: Option<MessageTopic>,
}

impl ViewedChat {
    pub(super) fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(ViewedInner {
                view_seq: 0,
                chat: None,
                topic: None,
            })),
        }
    }

    fn lock(&self) -> MutexGuard<'_, ViewedInner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The chat a history page may mark read. `None` means the user left.
    #[must_use]
    pub(super) fn get(&self) -> Option<i64> {
        self.lock().chat
    }

    /// The topic a history page may mark read. `None` is a chat with no topic.
    #[must_use]
    pub(super) fn get_topic(&self) -> Option<MessageTopic> {
        self.lock().topic
    }

    /// Caller side. Returns the `view_seq` the matching `ViewChat` must carry.
    /// A chat view clears any topic.
    #[must_use]
    pub(super) fn publish(&self, chat: Option<i64>) -> u64 {
        self.publish_topic(chat, None)
    }

    /// Caller side for one topic. Returns the `view_seq` `ViewTopic` must carry.
    #[must_use]
    pub(super) fn publish_topic(&self, chat: Option<i64>, topic: Option<MessageTopic>) -> u64 {
        let mut viewed = self.lock();
        viewed.view_seq = viewed.view_seq.wrapping_add(1);
        viewed.chat = chat;
        viewed.topic = topic;
        viewed.view_seq
    }

    /// Worker side. Applies `chat` and clears the topic while `view_seq` is current.
    /// `false` means a newer publish already replaced this one.
    pub(super) fn sync(&self, view_seq: u64, chat: Option<i64>) -> bool {
        self.sync_topic(view_seq, chat, None)
    }

    /// Worker side for one topic.
    pub(super) fn sync_topic(
        &self,
        view_seq: u64,
        chat: Option<i64>,
        topic: Option<MessageTopic>,
    ) -> bool {
        let mut viewed = self.lock();
        if viewed.view_seq == view_seq {
            viewed.chat = chat;
            viewed.topic = topic;
            true
        } else {
            false
        }
    }

    /// The session closed. A `ViewChat` queued before this no longer applies.
    pub(super) fn clear(&self) {
        let mut viewed = self.lock();
        viewed.view_seq = viewed.view_seq.wrapping_add(1);
        viewed.chat = None;
        viewed.topic = None;
    }
}

/// History of one topic calls `viewMessages` only while that topic is open.
#[must_use]
pub(super) fn should_mark_topic_viewed(
    viewed: Option<i64>,
    viewed_topic: Option<MessageTopic>,
    chat_id: i64,
    topic: MessageTopic,
) -> bool {
    viewed == Some(chat_id) && viewed_topic == Some(topic)
}

#[must_use]
pub(super) fn message_id(chat_id: i64, message_id: i64) -> String {
    format!("telegram:{chat_id}:{message_id}")
}

/// Split `telegram:<chat>:<message>` back into TDLib ids.
#[must_use]
pub(super) fn parse_message_id(message_id: &str) -> Option<(i64, i64)> {
    let rest = message_id.strip_prefix("telegram:")?;
    let (chat, message) = rest.split_once(':')?;
    if chat.starts_with('+') || message.starts_with('+') {
        return None;
    }
    Some((chat.parse().ok()?, message.parse().ok()?))
}

/// What the worker does with a request for older messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum OlderStep {
    /// Ask TDLib for the page before this message.
    Fetch,
    /// An earlier empty page reached the start of the chat: no TDLib call.
    AtStart,
    /// The same anchor was already served: no second TDLib call.
    Repeat,
}

/// Per-chat state of older-history requests: the start of the chat once an
/// empty page came, and the last anchor served. The worker runs one TDLib
/// call at a time, so this gate only drops repeats and ends at the start.
#[derive(Debug, Default)]
pub(super) struct OlderHistory {
    at_start: HashMap<i64, bool>,
    last_anchor: HashMap<i64, i64>,
}

impl OlderHistory {
    pub(super) fn new() -> Self {
        Self::default()
    }

    pub(super) fn begin(&self, chat_id: i64, before: i64) -> OlderStep {
        if self.at_start.get(&chat_id).copied().unwrap_or(false) {
            return OlderStep::AtStart;
        }
        if self.last_anchor.get(&chat_id) == Some(&before) {
            return OlderStep::Repeat;
        }
        OlderStep::Fetch
    }

    /// Record a fetched page. Returns `more`. Only an empty TDLib page marks
    /// the start of the chat. A page with only the anchor records nothing, so
    /// a later request for the same anchor can try again (PR #52 review).
    pub(super) fn finish(&mut self, chat_id: i64, before: i64, page: PageOutcome) -> bool {
        match page {
            PageOutcome::Older(_) => {
                self.last_anchor.insert(chat_id, before);
                self.at_start.insert(chat_id, false);
                true
            }
            PageOutcome::Empty => {
                self.last_anchor.insert(chat_id, before);
                self.at_start.insert(chat_id, true);
                false
            }
            PageOutcome::OnlyAnchor => true,
        }
    }

    /// Drop the pagination state of a chat that left the main list. Its cached
    /// messages go away too, so a later load must not reuse an old anchor or
    /// an old start-of-chat mark (PR #52 review).
    pub(super) fn forget(&mut self, chat_id: i64) {
        self.at_start.remove(&chat_id);
        self.last_anchor.remove(&chat_id);
    }

    /// Messages of this chat were deleted. If they were the whole last page,
    /// the oldest shown message is the old anchor again. Clear the repeat
    /// gate so that request fetches (PR #52 review). The start-of-chat mark
    /// stays: a delete adds no older message.
    pub(super) fn messages_deleted(&mut self, chat_id: i64) {
        self.last_anchor.remove(&chat_id);
    }

    /// Forget a chat when `effect` removes it from the list.
    pub(super) fn follow(&mut self, effect: Option<&ChatEffect>) {
        if let Some(ChatEffect::Remove(id)) = effect
            && let Some(chat_id) = parse_telegram_chat_id(id)
        {
            self.forget(chat_id);
        }
    }

    /// `more` for an answer without a TDLib call.
    #[must_use]
    pub(super) fn more(&self, chat_id: i64) -> bool {
        !self.at_start.get(&chat_id).copied().unwrap_or(false)
    }
}

/// How an older-history request ends: `more`, and the note for this chat.
/// A failed page is a note for the chat, not an account `Error` status, and
/// it is not the start of the chat, so a later scroll can try again. A
/// success sends no note, which clears an earlier one (#57).
pub(super) fn older_end(result: Result<bool, ()>) -> (bool, Option<String>) {
    match result {
        Ok(more) => (more, None),
        Err(()) => (true, Some(OLDER_NOT_LOADED.into())),
    }
}

/// What one TDLib history page held, relative to the anchor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PageOutcome {
    /// This many messages older than the anchor.
    Older(usize),
    /// Only the anchor itself (TDLib can return a short page before it has
    /// the older ones): nothing new yet, retryable. Not the start of the chat.
    OnlyAnchor,
    /// TDLib returned no message at all: the start of the chat.
    Empty,
}

/// Classify a page by its raw size (before the anchor is removed) and the
/// number of messages older than the anchor.
#[must_use]
pub(super) const fn page_outcome(raw_len: usize, older_len: usize) -> PageOutcome {
    if older_len > 0 {
        PageOutcome::Older(older_len)
    } else if raw_len == 0 {
        PageOutcome::Empty
    } else {
        PageOutcome::OnlyAnchor
    }
}

/// Keep only messages older than the anchor, oldest first. TDLib may return
/// the anchor itself; it is already on screen.
#[must_use]
pub(super) fn older_than<T>(newest_first: Vec<T>, before: i64, id: impl Fn(&T) -> i64) -> Vec<T> {
    let mut older: Vec<T> = newest_first
        .into_iter()
        .filter(|item| id(item) < before)
        .collect();
    older.reverse();
    older
}

#[must_use]
pub(super) fn is_end_of_chat_list(code: i32) -> bool {
    code == END_OF_CHAT_LIST
}

/// TDLib history is newest-first. The thread shows oldest-first.
#[must_use]
pub(super) fn chronological<T>(newest_first: Vec<T>) -> Vec<T> {
    let mut items = newest_first;
    items.reverse();
    items
}

#[must_use]
pub(super) fn to_chat_message(message: &InboxMessage) -> ChatMessage {
    ChatMessage {
        protocol: ProtocolId::Telegram,
        conversation_id: conversation_id(message.chat_id),
        id: message_id(message.chat_id, message.message_id),
        body: message.body.clone(),
        sent_at: message.sent_at,
        arrival: crate::Arrival::History,
        outbound: message.outgoing,
        delivery: if message.outgoing {
            message.delivery
        } else {
            Delivery::Sent
        },
        topic: message.topic,
        links: Vec::new(),
        photo: None,
        audio: None,
        video: None,
        file: None,
        reactions: Vec::new(),
        reply_quote: None,
        reply_to: None,
        edited: false,
        keyboard: None,
        link_preview: None,
        sender_id: (!message.outgoing).then(|| message.party.id()),
        mentions_me: message.mentions_me,
    }
}

fn conversation_from(chat_id: i64, chat: &ChatRecord, mute: ScopeMute) -> Conversation {
    Conversation {
        protocol: ProtocolId::Telegram,
        id: conversation_id(chat_id),
        title: chat.title.clone(),
        participant: chat.participant.clone(),
        preview: chat.preview.clone(),
        unread: chat.unread,
        order: chat.order,
        last_at: chat.last_at,
        is_group: chat.is_group,
        writable: true,
        placeholder: false,
        muted: mute.muted,
        mentions_notify: !mute.mentions_off,
        has_topics: chat.has_topics,
        avatar: crate::media::ChatAvatar {
            file_id: chat.photo_file_id,
            accent: chat.accent,
            ..crate::media::ChatAvatar::default()
        },
    }
}

fn fallback_title(title: &str) -> String {
    let trimmed = title.trim();
    if trimmed.is_empty() {
        "Chat".into()
    } else {
        trimmed.to_string()
    }
}

fn unread_count(count: i32) -> u32 {
    u32::try_from(count).unwrap_or(0)
}

fn one_line_preview(text: &str) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = flat.chars();
    let truncated: String = chars.by_ref().take(PREVIEW_CHARS).collect();
    if chars.next().is_some() {
        format!("{truncated}…")
    } else {
        truncated
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seed<'a>(title: &'a str, order: i64, unread: i32, preview: &'a str) -> ChatSeed<'a> {
        ChatSeed {
            title,
            order,
            unread,
            preview,
            participant: title,
            last_at: 0,
            is_group: false,
            scope: MuteScope::Private,
            mute: ChatMute::default(),
            has_topics: false,
            peer: None,
            photo_file_id: None,
            accent: 0,
            last_read_outbox: 0,
        }
    }

    /// A forum has topics from its supergroup, not from the "View as
    /// topics" switch of Telegram. A bot with the same number is another
    /// owner.
    #[test]
    fn a_forum_supergroup_gives_its_chat_topics() {
        let mut directory = ChatDirectory::new();
        let forum = TopicOwner::Forum(7);
        let mut group = seed("Forum", 5, 0, "");
        group.peer = Some(forum);
        directory.upsert(-1_000_000_000_007, group);
        let mut bot = seed("Bot", 4, 0, "");
        bot.peer = Some(TopicOwner::Bot(7));
        directory.upsert(7, bot);

        let effects = directory.note_topic_owner(forum, true);
        assert_eq!(effects.len(), 1, "only the chat of the supergroup");
        assert!(directory.has_topics(-1_000_000_000_007));
        assert!(!directory.has_topics(7), "the bot is another owner");
        assert!(directory.owner_has_topics(forum));
        assert!(
            directory.note_topic_owner(forum, true).is_empty(),
            "no change, no effect"
        );

        directory.note_topic_owner(forum, false);
        assert!(!directory.has_topics(-1_000_000_000_007));
    }

    fn muted_row(effect: Option<ChatEffect>) -> bool {
        match effect {
            Some(ChatEffect::Upsert(row)) => row.muted,
            other => panic!("expected an upsert, got {other:?}"),
        }
    }

    /// Codex P1 on #177: leaving the thread clears the open chat, so a later
    /// message is not marked viewed. Focus names it again.
    #[test]
    fn leaving_the_chat_stops_marking_live_messages_viewed() {
        let mut open = viewed_chat_id(Some("telegram:42"));
        assert_eq!(live_message_to_view(open, 42, 99), Some((42, 99)));
        assert_eq!(
            live_message_to_view(open, 7, 1),
            None,
            "a different chat stays unread"
        );
        open = viewed_chat_id(None);
        assert_eq!(
            live_message_to_view(open, 42, 100),
            None,
            "leaving stops viewMessages"
        );
        open = viewed_chat_id(Some("not-a-telegram-chat"));
        assert_eq!(
            live_message_to_view(open, 42, 101),
            None,
            "a foreign id does not keep the old chat"
        );
        open = viewed_chat_id(Some("telegram:42"));
        assert_eq!(
            live_message_to_view(open, 42, 103),
            Some((42, 103)),
            "returning names the chat again"
        );
    }

    /// Codex P1 on #177: history `viewMessages` waits until `getChatHistory`
    /// returns, and `ViewChat` is still queued then. The caller publishes the
    /// cell immediately. The mark runs only while that cell names the page.
    #[test]
    fn history_mark_read_is_skipped_when_the_view_leaves_during_load() {
        let viewed = ViewedChat::new();
        let opened = viewed.publish(Some(42));
        assert!(
            should_mark_history_viewed(viewed.get(), viewed.get_topic(), 42),
            "the page is marked while this chat is still viewed"
        );

        // Blur, or leaving the thread, lands before the worker finishes the load.
        // The worker's `open_chat` is still 42: `ViewChat(None)` is queued
        // behind `OpenChat`. The cell is what the mark must read.
        let left = viewed.publish(None);
        assert!(
            !should_mark_history_viewed(viewed.get(), viewed.get_topic(), 42),
            "a queued ViewChat(None) skips viewMessages"
        );
        assert!(
            live_message_to_view(viewed.get(), 42, 11).is_none(),
            "a message that arrived after the blur is not marked while ViewChat is queued"
        );
        assert!(
            !viewed.sync(opened, Some(42)),
            "the queued ViewChat for the old chat is stale"
        );
        assert!(
            live_message_to_view(viewed.get(), 42, 12).is_none(),
            "a stale ViewChat does not mark that message"
        );
        assert!(
            !should_mark_history_viewed(viewed.get(), viewed.get_topic(), 42),
            "the queued ViewChat for the old chat does not undo the blur"
        );
        viewed.sync(left, None);
        assert!(!should_mark_history_viewed(
            viewed.get(),
            viewed.get_topic(),
            42
        ));

        // A switch names the new chat before its history page is ready.
        let switched = viewed.publish(Some(7));
        assert!(
            !should_mark_history_viewed(viewed.get(), viewed.get_topic(), 42),
            "history for the chat the user left is not marked"
        );
        assert!(
            should_mark_history_viewed(viewed.get(), viewed.get_topic(), 7),
            "history for the chat they opened is marked"
        );
        viewed.sync(opened, Some(42));
        assert_eq!(viewed.get(), Some(7), "a stale view_seq does not win");
        viewed.sync(switched, Some(7));
        assert!(should_mark_history_viewed(
            viewed.get(),
            viewed.get_topic(),
            7
        ));
        assert!(
            should_mark_history_viewed(Some(-100), None, -100),
            "a channel id is still that chat"
        );

        viewed.clear();
        assert!(
            !should_mark_history_viewed(viewed.get(), viewed.get_topic(), 7),
            "close clears the viewed chat"
        );
        viewed.sync(switched, Some(7));
        assert!(
            viewed.get().is_none(),
            "a ViewChat queued before close does not restore it"
        );
    }

    /// A topic click while the chat-wide page is in flight publishes the same
    /// chat id. That page must not mark every topic read.
    #[test]
    fn a_chat_wide_page_is_not_marked_read_while_a_topic_is_open() {
        let viewed = ViewedChat::new();
        let _opened = viewed.publish(Some(42));
        assert!(should_mark_history_viewed(
            viewed.get(),
            viewed.get_topic(),
            42
        ));
        let _topic = viewed.publish_topic(Some(42), Some(MessageTopic::Forum(7)));
        assert_eq!(viewed.get(), Some(42));
        assert!(
            !should_mark_history_viewed(viewed.get(), viewed.get_topic(), 42),
            "the chat-wide page waits; the topic page marks its own ids"
        );
        assert!(should_mark_topic_viewed(
            viewed.get(),
            viewed.get_topic(),
            42,
            MessageTopic::Forum(7),
        ));
    }

    #[test]
    fn forum_topic_pages_follow_the_total_and_stop_at_the_cap() {
        let mut cursor = TopicListCursor::start();
        let mut pages = 0u32;
        while let Some(next) = cursor.advance(TOPIC_PAGE_LIMIT, 350, 1, 10, pages as i32 + 1) {
            pages += 1;
            cursor = next;
        }
        pages += 1;
        assert_eq!(
            pages, 4,
            "350 topics take four pages, past the old cap of two"
        );
        assert_eq!(cursor.seen, 300);
        assert!(
            cursor.advance(50, 350, 2, 20, 99).is_none(),
            "the last short page reaches total_count"
        );

        let stuck = TopicListCursor::start();
        assert!(
            stuck.advance(TOPIC_PAGE_LIMIT, 500, 0, 0, 0).is_none(),
            "an offset that does not move does not loop"
        );

        let mut cursor = TopicListCursor::start();
        let mut pages = 0u32;
        loop {
            pages += 1;
            let Some(next) =
                cursor.advance(TOPIC_PAGE_LIMIT, 10_000, 3, i64::from(pages), pages as i32)
            else {
                break;
            };
            cursor = next;
        }
        assert_eq!(pages, TOPIC_PAGE_CAP);
        assert_eq!(cursor.pages, TOPIC_PAGE_CAP - 1);
    }

    #[test]
    fn an_uncached_forum_topic_is_stored_and_a_later_row_replaces_its_counts() {
        let mut topics = HashMap::new();
        let first = ChatTopic {
            protocol: ProtocolId::Telegram,
            conversation_id: "telegram:9".into(),
            topic: MessageTopic::Forum(4),
            name: "Trail".into(),
            unread: 4,
            last_at: 10,
            general: false,
            hidden: false,
            closed: false,
            muted: false,
        };
        assert!(cache_topic(&mut topics, &first));
        assert_eq!(topics.get(&(9, 4)).map(|row| row.unread), Some(4));
        let mut read = first.clone();
        read.unread = 0;
        read.last_at = 30;
        read.muted = true;
        assert!(cache_topic(&mut topics, &read));
        let row = topics.get(&(9, 4)).expect("cached");
        assert_eq!(row.unread, 0);
        assert_eq!(row.last_at, 30);
        assert!(row.muted);
        assert_eq!(topics.len(), 1);
        assert!(
            cache_topic(&mut topics, &read),
            "an identical row is stored again, so the caller still tells the core"
        );
    }

    /// A forum whose topic list fails waits before the next try, so the
    /// updates after it do not each wait for a server round trip.
    #[test]
    fn a_failed_topic_list_waits_longer_each_time() {
        let mut lists = TopicLists::default();
        let start = Instant::now();
        assert_eq!(lists.due(&[3, 5], start), vec![3, 5]);
        lists.loaded(3);
        lists.failed(5, start);
        assert!(
            lists.due(&[3, 5], start).is_empty(),
            "a loaded list and a new failure are not due"
        );
        let first = start + TOPIC_RETRY_FIRST;
        assert_eq!(lists.due(&[3, 5], first), vec![5]);
        lists.failed(5, first);
        assert!(
            lists.due(&[3, 5], first + TOPIC_RETRY_FIRST).is_empty(),
            "the second wait is twice as long"
        );
        assert_eq!(lists.due(&[3, 5], first + TOPIC_RETRY_FIRST * 2), vec![5]);
        for _ in 0..20 {
            lists.failed(5, start);
        }
        assert!(
            lists
                .due(&[5], start + TOPIC_RETRY_MAX - Duration::from_secs(1))
                .is_empty()
        );
        assert_eq!(
            lists.due(&[5], start + TOPIC_RETRY_MAX),
            vec![5],
            "the wait stops at the longest wait"
        );
        lists.loaded(5);
        assert_eq!(
            lists.due(&[3, 5], start),
            vec![3],
            "chat 3 left the list in the last pass, so its list loads again"
        );
    }

    /// TDLib sends `updateForumTopic` for each topic at start. Only a moved
    /// read mark or a new topic of a loaded forum asks the server again.
    #[test]
    fn a_topic_update_fetches_only_a_changed_or_new_topic() {
        let mut lists = TopicLists::default();
        assert!(
            !lists.needs_fetch(7, 1, 50),
            "a forum with no list waits for the list load"
        );
        lists.loaded(7);
        lists.note_read(7, 1, 50);
        assert!(!lists.needs_fetch(7, 1, 50), "same read mark: no fetch");
        assert!(lists.needs_fetch(7, 1, 60), "the read mark moved");
        assert!(lists.needs_fetch(7, 2, 0), "a new topic of a loaded forum");
        lists.forget(7);
        assert!(!lists.needs_fetch(7, 1, 50), "the chat left the list");
        lists.loaded(8);
        lists.note_read(8, 3, 9);
        assert!(lists.due(&[9], Instant::now()).contains(&9));
        assert!(
            !lists.needs_fetch(8, 3, 10),
            "a chat that is not listed is forgotten with its read marks"
        );
    }

    /// The core drops a chat's topics when the conversation leaves. The
    /// worker cache must drop them too, or the next message never fetches
    /// the row.
    #[test]
    fn a_removed_chat_drops_its_cached_topics() {
        let mut topics = HashMap::new();
        let mut lists = TopicLists::default();
        let row = |chat: i64, id: i64, name: &str| ChatTopic {
            protocol: ProtocolId::Telegram,
            conversation_id: conversation_id(chat),
            topic: MessageTopic::Forum(id),
            name: name.into(),
            unread: 1,
            last_at: id,
            general: id == 1,
            hidden: id == 1,
            closed: id == 1,
            muted: false,
        };
        assert!(cache_topic(&mut topics, &row(9, 1, "General")));
        assert!(cache_topic(&mut topics, &row(9, 4, "Trail")));
        assert!(cache_topic(&mut topics, &row(8, 2, "Other")));
        lists.loaded(9);
        lists.loaded(8);
        forget_chat_topics(&mut topics, &mut lists, 9);
        assert!(
            topics.keys().all(|(chat, _)| *chat != 9),
            "chat 9 left the cache"
        );
        assert!(!lists.is_loaded(9));
        assert!(lists.is_loaded(8));
        assert_eq!(topics.len(), 1);
        let again = row(9, 4, "Trail");
        assert!(
            cache_topic(&mut topics, &again),
            "the next fetch stores the row, so the core is told"
        );
        assert_eq!(
            topics.get(&(9, 4)).map(|topic| topic.name.as_str()),
            Some("Trail")
        );
    }

    #[test]
    fn a_chat_is_muted_by_its_own_setting_or_by_its_scope() {
        let mut directory = ChatDirectory::new();
        assert!(!muted_row(directory.upsert(1, seed("Ada", 9, 0, ""))));
        // Own setting wins over the scope.
        let own = ChatMute {
            use_default: false,
            mute_for: 3600,
            ..ChatMute::default()
        };
        assert!(muted_row(directory.set_mute(1, own)));
        // The private scope is muted: chat 2 follows it, chat 1 keeps its own.
        directory.upsert(2, seed("Bob", 8, 0, ""));
        directory.upsert(
            3,
            ChatSeed {
                scope: MuteScope::Group,
                ..seed("Team", 7, 0, "")
            },
        );
        let muted = ScopeMute {
            muted: true,
            mentions_off: false,
        };
        let changed = directory.set_scope_mute(MuteScope::Private, muted);
        let ids: Vec<String> = changed
            .iter()
            .map(|effect| match effect {
                ChatEffect::Upsert(row) => {
                    assert!(row.muted);
                    row.id.clone()
                }
                ChatEffect::Remove(_) => panic!("no removal"),
            })
            .collect();
        assert_eq!(ids, vec!["telegram:2"], "only chats that follow the scope");
        assert!(
            directory
                .set_scope_mute(MuteScope::Private, muted)
                .is_empty()
        );
        assert!(!muted_row(directory.set_preview(3, "hi", 1)), "other scope");
        // Unmute chat 1 with its own setting: 0 seconds left.
        let unmuted = ChatMute {
            use_default: false,
            mute_for: 0,
            ..ChatMute::default()
        };
        assert!(!muted_row(directory.set_mute(1, unmuted)));
    }

    /// #502: a mention notifies in a muted chat unless
    /// `disable_mention_notifications` is on: the value of the chat, or of
    /// its scope when the chat follows the scope.
    #[test]
    fn mentions_notify_by_the_chat_setting_or_by_its_scope() {
        fn mentions(effect: Option<ChatEffect>) -> (bool, bool) {
            match effect {
                Some(ChatEffect::Upsert(row)) => (row.muted, row.mentions_notify),
                other => panic!("expected an upsert, got {other:?}"),
            }
        }
        let group = |title| ChatSeed {
            scope: MuteScope::Group,
            ..seed(title, 9, 0, "")
        };
        let muted = ChatMute {
            use_default: false,
            mute_for: 3600,
            ..ChatMute::default()
        };
        let mut directory = ChatDirectory::new();
        directory.upsert(1, group("Team"));
        assert_eq!(mentions(directory.set_mute(1, muted)), (true, true));
        let own_off = ChatMute {
            use_default_mentions: false,
            mentions_off: true,
            ..muted
        };
        assert_eq!(mentions(directory.set_mute(1, own_off)), (true, false));

        // Chat 1 has its own mute and follows the scope for mentions. Chat 2
        // has its own value for mentions, so the scope does not change it.
        directory.set_mute(1, muted);
        directory.upsert(2, group("Club"));
        directory.set_mute(
            2,
            ChatMute {
                use_default_mentions: false,
                ..muted
            },
        );
        let scope_off = ScopeMute {
            muted: false,
            mentions_off: true,
        };
        let changed = directory.set_scope_mute(MuteScope::Group, scope_off);
        assert_eq!(changed.len(), 1, "only the chat that follows the scope");
        assert_eq!(mentions(changed.into_iter().next()), (true, false));
        assert_eq!(mentions(directory.set_preview(2, "hi", 1)), (true, true));
    }

    #[test]
    fn chat_ids_round_trip_and_reject_placeholders() {
        assert_eq!(conversation_id(42), "telegram:42");
        assert_eq!(parse_telegram_chat_id("telegram:42"), Some(42));
        assert_eq!(parse_telegram_chat_id("telegram:-100"), Some(-100));
        assert_eq!(parse_telegram_chat_id("telegram:ready"), None);
        assert_eq!(parse_telegram_chat_id("telegram:saved"), None);
        assert_eq!(parse_telegram_chat_id("telegram:"), None);
        assert_eq!(parse_telegram_chat_id("telegram:+42"), None);
        assert_eq!(parse_telegram_chat_id("slack:1"), None);
        assert_eq!(message_id(42, 7), "telegram:42:7");
    }

    #[test]
    fn main_list_hides_zero_order_and_sorts_by_order_field() {
        let mut directory = ChatDirectory::new();
        assert!(directory.upsert(1, seed("Hidden", 0, 3, "nope")).is_none());
        let ChatEffect::Upsert(low) = directory
            .upsert(2, seed("Low", 10, 1, "older"))
            .expect("listed")
        else {
            panic!("expected upsert");
        };
        let ChatEffect::Upsert(high) = directory
            .upsert(3, seed("High", 90, 4, "newer\nline"))
            .expect("listed")
        else {
            panic!("expected upsert");
        };
        assert_eq!(low.order, 10);
        assert_eq!(high.order, 90);
        assert_eq!(high.preview, "newer line");
        assert_eq!(high.unread, 4);
        assert!(high.order > low.order);

        let ChatEffect::Remove(id) = directory.set_main_order(3, 0).expect("removed") else {
            panic!("expected remove");
        };
        assert_eq!(id, "telegram:3");
        assert!(directory.set_main_order(3, 0).is_none());
        let listed = directory.listed();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, "telegram:2");
    }

    #[test]
    fn upsert_keeps_the_last_message_time_and_the_group_flag() {
        let mut directory = ChatDirectory::new();
        let ChatEffect::Upsert(chat) = directory
            .upsert(
                7,
                ChatSeed {
                    last_at: 1_700_000_000,
                    is_group: true,
                    ..seed("Team", 5, 0, "hi")
                },
            )
            .expect("listed")
        else {
            panic!("expected upsert");
        };
        assert_eq!(chat.last_at, 1_700_000_000);
        assert!(chat.is_group);
        let ChatEffect::Upsert(chat) = directory
            .set_preview(7, "later", 1_700_000_600)
            .expect("preview")
        else {
            panic!("expected upsert");
        };
        assert_eq!(chat.last_at, 1_700_000_600);
        assert!(chat.is_group, "a preview update keeps the chat kind");
    }

    #[test]
    fn a_last_message_update_without_a_main_position_removes_the_chat() {
        let mut directory = ChatDirectory::new();
        directory.upsert(4, seed("Archived later", 50, 0, "hi"));
        // A fake updateChatLastMessage: new text, positions without Main.
        let ChatEffect::Remove(id) = directory
            .set_main_position(4, None)
            .expect("the chat leaves the main list")
        else {
            panic!("expected remove");
        };
        assert_eq!(id, "telegram:4");
        assert!(
            directory
                .set_preview(4, "later text", 1_700_000_000)
                .is_none(),
            "a preview does not bring it back"
        );
        assert!(directory.listed().is_empty());
        let ChatEffect::Upsert(chat) = directory
            .set_main_position(4, Some(60))
            .expect("back in the main list")
        else {
            panic!("expected upsert");
        };
        assert_eq!(chat.order, 60);
    }

    #[test]
    fn update_chat_photo_drops_the_cached_file_id() {
        let mut directory = ChatDirectory::new();
        directory.upsert(4, seed("Ada", 2, 0, "hi"));
        let ChatEffect::Upsert(row) = directory.set_photo(4, Some(15)).expect("first photo") else {
            panic!("expected upsert");
        };
        assert_eq!(row.avatar.file_id, Some(15));
        assert_eq!(directory.photo_file_id(4), Some(15));

        let ChatEffect::Upsert(row) = directory.set_photo(4, Some(16)).expect("new photo") else {
            panic!("expected upsert");
        };
        assert_eq!(row.avatar.file_id, Some(16));
        assert_eq!(directory.photo_file_id(4), Some(16));
        assert_ne!(directory.photo_file_id(4), Some(15));

        let ChatEffect::Upsert(row) = directory.set_photo(4, None).expect("photo removed") else {
            panic!("expected upsert");
        };
        assert_eq!(row.avatar.file_id, None);
        assert_eq!(directory.photo_file_id(4), None);
        assert_eq!(row.avatar.accent, 0, "a photo update keeps the accent");

        let ChatEffect::Upsert(row) = directory.set_accent(4, 3).expect("accent") else {
            panic!("expected upsert");
        };
        assert_eq!(row.avatar.accent, 3);
        assert_eq!(row.avatar.file_id, None);
        assert_eq!(
            directory.set_accent(4, 99).and_then(|effect| match effect {
                ChatEffect::Upsert(row) => Some(row.avatar.accent),
                ChatEffect::Remove(_) => None,
            }),
            Some(0),
            "an accent outside 0–6 uses color 0"
        );
    }

    #[test]
    fn title_unread_and_preview_updates_emit_only_while_listed() {
        let mut directory = ChatDirectory::new();
        assert!(directory.set_title(5, "Later").is_none());
        directory.set_main_order(5, 8);
        let ChatEffect::Upsert(chat) = directory.set_title(5, "Saved").expect("title") else {
            panic!("upsert");
        };
        assert_eq!(chat.title, "Saved");
        let ChatEffect::Upsert(chat) = directory.set_unread(5, -1).expect("unread") else {
            panic!("upsert");
        };
        assert_eq!(chat.unread, 0);
        let ChatEffect::Upsert(chat) = directory
            .set_preview(5, &"word ".repeat(40), 1_700_000_000)
            .expect("preview")
        else {
            panic!("upsert");
        };
        assert!(chat.preview.chars().count() <= PREVIEW_CHARS + 1);
        assert!(chat.preview.ends_with('…'));
        assert!(!chat.preview.contains('\n'));
        assert_eq!(chat.last_at, 1_700_000_000);
        let ChatEffect::Upsert(chat) = directory.set_preview(5, "", 0).expect("cleared") else {
            panic!("upsert");
        };
        assert_eq!(chat.preview, "");
        assert_eq!(chat.title, "Saved");
    }

    #[test]
    fn names_drop_blank_users_and_never_need_a_phone() {
        let mut names = NameBook::new();
        names.remember_user(7, "  ", "");
        assert_eq!(names.user_label(7), "Telegram user");
        names.remember_user(7, "Ada", "Lovelace");
        assert_eq!(names.user_label(7), "Ada Lovelace");
        let message = InboxMessage {
            chat_id: 9,
            message_id: 3,
            outgoing: false,
            party: MessageParty::User(7),
            body: "hello".into(),
            delivery: Delivery::Sent,
            sent_at: 1_700_000_000,
            topic: None,
            mentions_me: true,
        };
        let mapped = to_chat_message(&message);
        assert_eq!(mapped.sender_id, Some(names.user(7).id));
        assert_eq!(names.user(7).name, "Ada Lovelace");
        assert_eq!(names.user(7).id.as_str(), conversation_id(7));
        assert_eq!(mapped.sent_at, 1_700_000_000);
        assert!(!mapped.outbound);
        assert!(mapped.mentions_me);
        assert_eq!(mapped.id, "telegram:9:3");
        let mine = InboxMessage {
            outgoing: true,
            body: "ping".into(),
            ..message
        };
        assert_eq!(to_chat_message(&mine).sender_id, None);
        assert!(to_chat_message(&mine).outbound);
    }

    #[test]
    fn delivery_maps_only_for_outgoing_and_message_ids_parse_back() {
        let failed = InboxMessage {
            chat_id: 9,
            message_id: 4,
            outgoing: true,
            party: MessageParty::User(1),
            body: "ping".into(),
            delivery: Delivery::Failed,
            sent_at: 0,
            topic: None,
            mentions_me: false,
        };
        assert_eq!(to_chat_message(&failed).delivery, Delivery::Failed);
        let inbound = InboxMessage {
            outgoing: false,
            delivery: Delivery::Pending,
            ..failed
        };
        assert_eq!(to_chat_message(&inbound).delivery, Delivery::Sent);
        assert_eq!(parse_message_id("telegram:9:4"), Some((9, 4)));
        assert_eq!(parse_message_id("telegram:-100:7"), Some((-100, 7)));
        assert_eq!(parse_message_id("telegram:9"), None);
        assert_eq!(parse_message_id("telegram:+9:4"), None);
        assert_eq!(parse_message_id("slack:9:4"), None);
    }

    #[test]
    fn older_pages_merge_oldest_first_and_stop_at_the_start() {
        // TDLib gives newest first and can include the anchor (id 50).
        let page = older_than(vec![50, 49, 48, 47], 50, |id| *id);
        assert_eq!(page, vec![47, 48, 49], "oldest first, anchor dropped");
        assert_eq!(OLDER_PAGE_LIMIT, 50);

        let mut gate = OlderHistory::new();
        assert_eq!(gate.begin(1, 50), OlderStep::Fetch);
        assert!(
            gate.finish(1, 50, page_outcome(4, page.len())),
            "more can load"
        );
        assert_eq!(
            gate.begin(1, 50),
            OlderStep::Repeat,
            "the same anchor is not fetched twice"
        );
        assert_eq!(gate.begin(1, 47), OlderStep::Fetch, "the next page");
        assert!(
            !gate.finish(1, 47, page_outcome(0, 0)),
            "an empty page is the start of the chat"
        );
        assert_eq!(gate.begin(1, 12), OlderStep::AtStart);
        assert!(!gate.more(1));
        assert_eq!(
            gate.begin(2, 9),
            OlderStep::Fetch,
            "other chats are separate"
        );
        assert!(gate.more(2));
    }

    #[test]
    fn an_anchor_only_page_is_retryable_not_the_start_of_the_chat() {
        // TDLib returned a short page that holds only the anchor (id 50).
        let page = older_than(vec![50], 50, |id| *id);
        assert!(page.is_empty());
        let outcome = page_outcome(1, page.len());
        assert_eq!(outcome, PageOutcome::OnlyAnchor);

        let mut gate = OlderHistory::new();
        assert_eq!(gate.begin(1, 50), OlderStep::Fetch);
        assert!(gate.finish(1, 50, outcome), "more = true: nothing new yet");
        assert!(gate.more(1));
        assert_eq!(
            gate.begin(1, 50),
            OlderStep::Fetch,
            "the same anchor can be asked again later"
        );
        assert!(
            gate.finish(1, 50, page_outcome(3, 2)),
            "then the older page comes"
        );
        assert_eq!(page_outcome(0, 0), PageOutcome::Empty);
        assert!(
            !gate.finish(1, 48, PageOutcome::Empty),
            "only an empty page ends it"
        );
        assert_eq!(gate.begin(1, 10), OlderStep::AtStart);
    }

    #[test]
    fn a_chat_that_leaves_the_main_list_loses_its_older_history_state() {
        let mut directory = ChatDirectory::new();
        directory.upsert(3, seed("Ada", 9, 0, ""));
        let mut gate = OlderHistory::new();
        assert!(gate.finish(3, 50, PageOutcome::Older(2)));
        assert!(!gate.finish(3, 20, PageOutcome::Empty));
        assert!(gate.finish(4, 70, PageOutcome::Older(1)));
        assert_eq!(gate.begin(3, 20), OlderStep::AtStart);

        // Archived: the chat and its cached messages leave the inbox.
        let removed = directory.set_main_order(3, 0);
        assert!(matches!(removed, Some(ChatEffect::Remove(_))));
        gate.follow(removed.as_ref());
        assert!(gate.more(3), "no stale start-of-chat mark");
        assert_eq!(gate.begin(3, 20), OlderStep::Fetch);
        assert_eq!(gate.begin(3, 50), OlderStep::Fetch, "no stale anchor");
        assert_eq!(
            gate.begin(4, 70),
            OlderStep::Repeat,
            "other chats keep theirs"
        );

        // An update that keeps the chat listed forgets nothing.
        let mut gate = OlderHistory::new();
        assert!(gate.finish(3, 50, PageOutcome::Older(2)));
        let kept = directory.set_main_order(3, 5);
        assert!(matches!(kept, Some(ChatEffect::Upsert(_))));
        gate.follow(kept.as_ref());
        gate.follow(None);
        assert_eq!(gate.begin(3, 50), OlderStep::Repeat);
    }

    #[test]
    fn a_deleted_last_page_does_not_consume_its_anchor() {
        let mut gate = OlderHistory::new();
        // Anchor 50 loaded 47..=49; then all three are deleted, so the UI
        // asks again from 50.
        assert!(gate.finish(1, 50, PageOutcome::Older(3)));
        assert!(gate.finish(2, 80, PageOutcome::Older(1)));
        assert_eq!(gate.begin(1, 50), OlderStep::Repeat);
        gate.messages_deleted(1);
        assert_eq!(gate.begin(1, 50), OlderStep::Fetch, "not consumed");
        assert_eq!(
            gate.begin(2, 80),
            OlderStep::Repeat,
            "other chats keep theirs"
        );

        // The start of the chat stays the start.
        assert!(!gate.finish(1, 50, PageOutcome::Empty));
        gate.messages_deleted(1);
        assert_eq!(gate.begin(1, 50), OlderStep::AtStart);
    }

    #[test]
    fn a_failed_older_page_is_a_chat_note_and_a_success_clears_it() {
        let (more, note) = older_end(Err(()));
        assert!(more, "a later scroll can try again");
        assert_eq!(note.as_deref(), Some(OLDER_NOT_LOADED));
        assert_eq!(older_end(Ok(true)), (true, None), "success clears the note");
        assert_eq!(older_end(Ok(false)), (false, None));

        let src = include_str!("tdlib.rs");
        let load = &src[src.find("async fn load_older(").expect("load_older")..];
        let load = &load[..load.find("\n}\n").expect("end")];
        assert!(
            !load.contains("emit_status("),
            "no account error for one page"
        );
        assert!(load.contains("older_end(Err(()))"));
        assert!(load.contains("older_end(Ok(more))"));
    }

    #[test]
    fn history_reverses_to_oldest_first_and_404_is_the_list_end() {
        assert_eq!(chronological(vec![3, 2, 1]), vec![1, 2, 3]);
        assert!(is_end_of_chat_list(END_OF_CHAT_LIST));
        assert!(!is_end_of_chat_list(400));
        assert_eq!(MAIN_CHAT_LIMIT, 30);
        assert_eq!(HISTORY_LIMIT, 40);
    }
}
