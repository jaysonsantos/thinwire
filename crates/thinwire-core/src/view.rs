//! Read-only view of the core state for one frame or one redraw.

use std::ops::Deref;

use thinwire_protocol::{ChatTopic, Conversation, ProtocolId, topic_mute_id};

use crate::ThemeMode;
use crate::clock::{Clock, ViewNow};
use crate::mutes::{ChatMute, NotifyLevel};
use crate::secrets::{Persistence, SecretStore};
use crate::settings::Settings;
use crate::state::Snapshot;

/// Borrow of the state. It derefs to [`Snapshot`], so a frontend reads
/// fields and `&self` methods. It cannot call a mutating method: changes go
/// through [`crate::Core::dispatch`].
#[derive(Clone, Copy)]
pub struct View<'a> {
    pub(crate) state: &'a Snapshot,
    pub(crate) secrets: &'a SecretStore,
    pub(crate) settings: &'a Settings,
    pub(crate) clock: Clock,
}

impl View<'_> {
    /// Telegram API credentials exist: publisher inject or keychain override.
    #[must_use]
    pub fn has_api_credentials(&self) -> bool {
        self.state.has_api_credentials(self.secrets)
    }

    /// How long a sign-in lasts with the secret store in use.
    #[must_use]
    pub fn persistence(&self) -> Persistence {
        self.secrets.persistence()
    }

    /// Now, in the zone of the core's clock (#120). Format every time from
    /// this value, never from the system clock directly.
    #[must_use]
    pub fn now(&self) -> ViewNow {
        self.clock.now()
    }

    /// The stored light/dark preference.
    #[must_use]
    pub fn theme(&self) -> ThemeMode {
        self.settings.theme()
    }

    /// Settings switch: desktop notifications on (#32).
    #[must_use]
    pub fn notifications(&self) -> bool {
        self.settings.notifications()
    }

    /// The account sidebar shows only the account icons.
    #[must_use]
    pub fn rail_collapsed(&self) -> bool {
        self.settings.rail_collapsed()
    }

    /// Settings choice: each other person of a chat has a bubble color.
    #[must_use]
    pub fn person_colors(&self) -> bool {
        self.settings.person_colors()
    }

    /// The emoji that the user picked last in the emoji picker, the newest
    /// first.
    #[must_use]
    pub fn recent_emoji(&self) -> &[String] {
        self.settings.recent_emoji()
    }

    /// When photos and videos download with no click.
    #[must_use]
    pub fn media_download(&self) -> crate::MediaDownload {
        self.settings.media_download()
    }

    /// The camera, the microphone, and the speaker of calls.
    #[must_use]
    pub fn call_devices(&self) -> &crate::CallDevices {
        self.settings.call_devices()
    }

    /// Settings switch: the app makes a card for a link with no card from
    /// its protocol.
    #[must_use]
    pub fn link_previews(&self) -> bool {
        self.settings.link_previews()
    }

    /// Settings switch: the other people of a chat see when the user types.
    #[must_use]
    pub fn send_typing(&self) -> bool {
        self.settings.send_typing()
    }

    /// Settings switch: notifications show the sender and the text (#32).
    #[must_use]
    pub fn notification_preview(&self) -> bool {
        self.settings.notification_preview()
    }

    /// The mute of one chat (#153). A protocol mute wins over a thinwire
    /// mute. A chat that is not listed has no protocol mute.
    #[must_use]
    pub fn chat_mute(&self, protocol: ProtocolId, conversation_id: &str) -> ChatMute {
        let protocol_muted = self
            .state
            .conversation(protocol, conversation_id)
            .is_some_and(|row| row.muted);
        let muted_here = self
            .settings
            .chat_mutes()
            .contains(protocol, conversation_id);
        ChatMute::of(protocol_muted, muted_here)
    }

    /// Which messages of one chat notify, as the user chose in thinwire
    /// (#486).
    #[must_use]
    pub fn notify_level(&self, protocol: ProtocolId, conversation_id: &str) -> NotifyLevel {
        self.settings.chat_mutes().level(protocol, conversation_id)
    }

    /// The level "Only mentions" is a choice for this chat: a group of an
    /// account whose adapter finds a mention of the user.
    #[must_use]
    pub fn offers_only_mentions(&self, row: &Conversation) -> bool {
        row.is_group
            && self
                .state
                .accounts
                .iter()
                .any(|account| account.caps.id == row.protocol && account.caps.finds_mentions)
    }

    /// The chats with unread messages that are not muted, in every
    /// protocol with a session. A forum is one chat. For the window title,
    /// "All chats", and a taskbar badge (#32).
    #[must_use]
    pub fn unread_total(&self) -> u32 {
        self.state.unread_total(self.settings.chat_mutes())
    }

    /// Settings switch: the Dock or the launcher shows the unread count
    /// (#513).
    #[must_use]
    pub fn unread_badge(&self) -> bool {
        self.settings.unread_badge()
    }

    /// Settings switch: the control endpoint answers (ADR 0016).
    #[must_use]
    pub fn local_control(&self) -> bool {
        self.settings.local_control()
    }

    /// Settings switch, stored: programs can use the window (ADR 0017).
    /// It shows in Settings also while the endpoint is off.
    #[must_use]
    pub fn local_control_ui_switch(&self) -> bool {
        self.settings.local_control_ui()
    }

    /// Window requests are allowed: the endpoint and the window switch
    /// are both on (ADR 0017).
    #[must_use]
    pub fn local_control_ui(&self) -> bool {
        self.settings.local_control() && self.settings.local_control_ui()
    }

    /// Settings switch, stored: programs can send messages (ADR 0018). It
    /// shows in Settings also while the endpoint is off.
    #[must_use]
    pub fn local_control_send_switch(&self) -> bool {
        self.settings.local_control_send()
    }

    /// The send request is allowed: the endpoint and the send switch are
    /// both on (ADR 0018).
    #[must_use]
    pub fn local_control_send(&self) -> bool {
        self.settings.local_control() && self.settings.local_control_send()
    }

    /// The count for the Dock or the launcher (#513):
    /// [`Self::unread_total`], or 0 when the switch is off. 0 shows no
    /// badge.
    #[must_use]
    pub fn badge_count(&self) -> u32 {
        if self.settings.unread_badge() {
            self.unread_total()
        } else {
            0
        }
    }

    /// The badge of one inbox row. A forum sums unmuted topics.
    #[must_use]
    pub fn display_unread(&self, row: &Conversation) -> u32 {
        self.state.display_unread(row, self.settings.chat_mutes())
    }

    /// Unread chats on an account chip: the chats that are not muted and
    /// have unread messages. A forum counts when an unmuted topic is unread.
    #[must_use]
    pub fn account_unread(&self, protocol: ProtocolId) -> u32 {
        self.state
            .account_display_unread(protocol, self.settings.chat_mutes())
    }

    /// Unread on one account chip, including a previous Signal number.
    #[must_use]
    pub fn account_row_unread(&self, account: &crate::state::AccountRow) -> u32 {
        self.state
            .account_display_unread_for(account, self.settings.chat_mutes())
    }

    /// The mute of one topic. A protocol mute wins.
    #[must_use]
    pub fn topic_mute(&self, topic: &ChatTopic) -> ChatMute {
        ChatMute::of(
            topic.muted,
            self.settings.chat_mutes().contains(
                topic.protocol,
                &topic_mute_id(&topic.conversation_id, topic.topic),
            ),
        )
    }

    /// The open topic, when the center pane shows one.
    #[must_use]
    pub fn open_topic(&self) -> Option<&ChatTopic> {
        self.selected_topic_row()
    }

    /// `Some` when the center pane shows the topic list of a forum or a bot.
    #[must_use]
    pub fn showing_topic_list(&self) -> bool {
        self.selected_conversation_row()
            .is_some_and(|row| row.has_topics && self.pane.topic.is_none())
    }

    /// Placeholder of the compose field.
    #[must_use]
    pub fn compose_hint(&self) -> String {
        match self.open_topic() {
            Some(topic) => format!("Message in {}", topic.name),
            None => "Message".into(),
        }
    }

    /// A closed topic does not take a message.
    #[must_use]
    pub fn topic_closed(&self) -> bool {
        self.open_topic().is_some_and(|topic| topic.closed)
    }
}

/// Test hook: a view over parts that a test owns.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
impl<'a> View<'a> {
    #[must_use]
    pub fn from_parts(
        state: &'a Snapshot,
        secrets: &'a SecretStore,
        settings: &'a Settings,
    ) -> Self {
        Self {
            state,
            secrets,
            settings,
            clock: Clock::System,
        }
    }

    /// The same view with another clock.
    #[must_use]
    pub const fn with_clock(mut self, clock: Clock) -> Self {
        self.clock = clock;
        self
    }
}

impl Deref for View<'_> {
    type Target = Snapshot;

    fn deref(&self) -> &Snapshot {
        self.state
    }
}
