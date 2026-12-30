//! Appearance settings. Missing file means System (ADR 0005).
//!
//! Theme changes update in-memory state on the UI thread. Disk writes run on a
//! tokio `spawn_blocking` worker so the frontend event loop never waits on
//! `create_dir_all` / `fs::write`. Overlapping jobs share a write lock and
//! re-check the persist epoch under that lock so `settings.toml` always matches
//! the latest theme.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use thinwire_protocol::ProtocolId;

use crate::ThemeMode;
use crate::mutes::{ChatMutes, NotifyLevel};

/// Disk write queued after a settings change. Run on a worker, never the UI thread.
pub struct PersistJob {
    path: PathBuf,
    contents: String,
    epoch: u64,
    latest: Arc<AtomicU64>,
    write_lock: Arc<Mutex<()>>,
    /// Write a temp file with mode 0600, then rename it (the muted chats,
    /// #153). Otherwise a plain write (`settings.toml`).
    private: bool,
}

impl PersistJob {
    /// Blocking write. Caller must run this on `spawn_blocking` / a test thread.
    pub fn run(self) {
        self.commit(true);
    }

    /// A private write: a temp file with mode 0600, then a rename.
    pub(crate) fn private(
        path: PathBuf,
        contents: String,
        epoch: u64,
        latest: Arc<AtomicU64>,
        write_lock: Arc<Mutex<()>>,
    ) -> Self {
        Self {
            path,
            contents,
            epoch,
            latest,
            write_lock,
            private: true,
        }
    }

    fn commit(self, check_before_lock: bool) {
        if check_before_lock && !self.is_current() {
            return;
        }
        let _guard = self
            .write_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !self.is_current() {
            return;
        }
        if self.private {
            // The error only: the file holds chat ids.
            if let Err(error) = crate::mutes::write_private(&self.path, &self.contents) {
                tracing::warn!(error = %error, "muted chats were not written");
            }
            return;
        }
        if let Some(parent) = self.path.parent()
            && let Err(error) = fs::create_dir_all(parent)
        {
            tracing::warn!(error = %error, "theme settings directory was not created");
            return;
        }
        if let Err(error) = fs::write(&self.path, self.contents) {
            tracing::warn!(error = %error, "theme settings were not written");
        }
    }

    fn is_current(&self) -> bool {
        self.latest.load(Ordering::Acquire) == self.epoch
    }

    /// Skip the opportunistic pre-lock check so tests can overlap jobs that
    /// already passed a naive epoch load before filesystem I/O.
    #[cfg(test)]
    fn run_after_naive_pre_io_check(self) {
        self.commit(false);
    }
}

/// Persisted appearance. Only the theme mode is stored in this beat.
#[derive(Debug, Clone)]
pub struct Settings {
    theme: ThemeMode,
    /// Desktop notifications for new messages (#32). Default on.
    notifications: bool,
    /// Show the sender and the message text in a notification. Default on.
    notification_preview: bool,
    /// The account sidebar shows only the account icons. Default off.
    rail_collapsed: bool,
    /// The chat list shows the chats of every account (#507). Default off.
    inbox_all: bool,
    /// Tell the other people of a chat when the user types (#510). Default on.
    send_typing: bool,
    /// The app reads the page of a link that has no card from its
    /// protocol, and shows a card. Default on.
    link_previews: bool,
    /// Show the unread count on the Dock or the launcher (#513). Default on.
    unread_badge: bool,
    /// Programs of this user can read chats and the window (ADR 0016).
    local_control: bool,
    /// Programs of this user can also use the window: click, type, and
    /// press keys (ADR 0017). Default off. It acts only with
    /// `local_control` on.
    local_control_ui: bool,
    /// Programs of this user can send messages with the `send` request
    /// (ADR 0018). Default off. It acts only with `local_control` on.
    local_control_send: bool,
    /// Each other person of a chat has a bubble color (#581). Default off:
    /// one color for the user and one for the other people.
    person_colors: bool,
    /// When photos and videos download with no click. Default: on an
    /// unmetered network.
    media_download: crate::MediaDownload,
    /// The camera, the microphone, and the speaker of calls (ADR 0019).
    call_devices: crate::CallDevices,
    path: PathBuf,
    persist_pending: bool,
    persist_epoch: u64,
    latest_persist: Arc<AtomicU64>,
    persist_lock: Arc<Mutex<()>>,
    /// Never write the file: the demo (#120) and tests.
    in_memory: bool,
    /// Chats muted in thinwire (#153). Their own file in the data dir.
    mutes: ChatMutes,
    /// Path of the WhatsApp helper program (ADR 0013). The app uses it when
    /// no helper is next to its own binary. Only the file sets it.
    whatsapp_helper: Option<PathBuf>,
    /// Path of the Signal helper program (ADR 0013, #248). Same rules as
    /// [`Self::whatsapp_helper`].
    signal_helper: Option<PathBuf>,
    /// Accepted Signal notice copy. `0` means the user has not accepted the
    /// current notice. Any other value is the version they accepted.
    signal_notice_version: u64,
    /// Accepted WhatsApp ban gate copy. `0` means the user has not accepted
    /// the current gate. Any other value is the version they accepted.
    whatsapp_gate_version: u64,
    /// The accounts after account 0 of each protocol (ADR 0014), in the
    /// order the user added them.
    extra_accounts: Vec<thinwire_protocol::ProtocolId>,
    /// The accounts in the order of the sidebar, after the user moved one.
    /// Empty: the order of the build.
    account_order: Vec<thinwire_protocol::ProtocolId>,
    /// The emoji that the user picked last in the emoji picker (#515), the
    /// newest first. [`RECENT_EMOJI_MAX`] at most.
    recent_emoji: Vec<String>,
}

/// The largest number of recent emoji.
pub const RECENT_EMOJI_MAX: usize = 16;

/// The longest emoji that the settings keep, in bytes. One emoji with
/// joiners and selectors is shorter.
const EMOJI_MAX_BYTES: usize = 64;

/// Settings key of the recent emoji.
const RECENT_EMOJI_KEY: &str = "recent_emoji";

/// Settings key of the accounts after account 0.
const ACCOUNTS_KEY: &str = "accounts";

/// Settings key of the order of the accounts in the sidebar.
const ACCOUNT_ORDER_KEY: &str = "account_order";

/// Settings key of the collapsed account sidebar.
const RAIL_COLLAPSED_KEY: &str = "rail_collapsed";
const INBOX_ALL_KEY: &str = "inbox_all";

/// Settings key of the outgoing typing state.
const SEND_TYPING_KEY: &str = "send_typing";
/// Settings key of the link cards that the app makes itself.
const LINK_PREVIEWS_KEY: &str = "link_previews";

/// Settings key of the unread count on the Dock or the launcher.
const UNREAD_BADGE_KEY: &str = "unread_badge";
const LOCAL_CONTROL_KEY: &str = "local_control";
const LOCAL_CONTROL_UI_KEY: &str = "local_control_ui";
const LOCAL_CONTROL_SEND_KEY: &str = "local_control_send";

/// Settings key of the bubble color for each person.
const PERSON_COLORS_KEY: &str = "person_colors";

/// Settings key of the automatic download of photos and videos.
const MEDIA_DOWNLOAD_KEY: &str = "media_download";

/// Settings keys of the devices of calls.
const CALL_CAMERA_KEY: &str = "call_camera";
const CALL_MICROPHONE_KEY: &str = "call_microphone";
const CALL_SPEAKER_KEY: &str = "call_speaker";

/// Settings key of the WhatsApp helper path.
const WHATSAPP_HELPER_KEY: &str = "whatsapp_helper";
/// Settings key of the Signal helper path.
const SIGNAL_HELPER_KEY: &str = "signal_helper";
/// Settings key of the accepted Signal notice copy.
const SIGNAL_NOTICE_VERSION_KEY: &str = "signal_notice_version";
/// Settings key of the accepted WhatsApp ban gate copy.
const WHATSAPP_GATE_VERSION_KEY: &str = "whatsapp_gate_version";

impl Settings {
    /// Load from the platform config dir, and the muted chats from the
    /// data dir. Missing or unreadable file → System, no mute.
    #[must_use]
    pub fn load() -> Self {
        Self::load_from(default_path()).with_chat_mutes(ChatMutes::load())
    }

    /// Use these muted chats. [`Self::load_from`] and [`Self::in_memory`]
    /// start with none in memory, so a test never reads the user's file.
    #[must_use]
    pub fn with_chat_mutes(mut self, mutes: ChatMutes) -> Self {
        self.mutes = mutes;
        self
    }

    #[must_use]
    pub fn load_from(path: PathBuf) -> Self {
        let theme = read_theme(&path).unwrap_or(ThemeMode::System);
        let whatsapp_helper = read_path(&path, WHATSAPP_HELPER_KEY);
        let signal_helper = read_path(&path, SIGNAL_HELPER_KEY);
        let signal_notice_version = read_u64(&path, SIGNAL_NOTICE_VERSION_KEY).unwrap_or(0);
        let whatsapp_gate_version = read_u64(&path, WHATSAPP_GATE_VERSION_KEY).unwrap_or(0);
        let extra_accounts = read_accounts(&path, ACCOUNTS_KEY, false);
        let account_order = read_accounts(&path, ACCOUNT_ORDER_KEY, true);
        let recent_emoji = read_recent_emoji(&path);
        Self {
            theme,
            notifications: read_bool(&path, "notifications").unwrap_or(true),
            notification_preview: read_bool(&path, "notification_preview").unwrap_or(true),
            rail_collapsed: read_bool(&path, RAIL_COLLAPSED_KEY).unwrap_or(false),
            inbox_all: read_bool(&path, INBOX_ALL_KEY).unwrap_or(false),
            send_typing: read_bool(&path, SEND_TYPING_KEY).unwrap_or(true),
            link_previews: read_bool(&path, LINK_PREVIEWS_KEY).unwrap_or(true),
            unread_badge: read_bool(&path, UNREAD_BADGE_KEY).unwrap_or(true),
            local_control: read_bool(&path, LOCAL_CONTROL_KEY).unwrap_or(false),
            local_control_ui: read_bool(&path, LOCAL_CONTROL_UI_KEY).unwrap_or(false),
            local_control_send: read_bool(&path, LOCAL_CONTROL_SEND_KEY).unwrap_or(false),
            person_colors: read_bool(&path, PERSON_COLORS_KEY).unwrap_or(false),
            media_download: read_word(&path, MEDIA_DOWNLOAD_KEY)
                .and_then(|word| crate::MediaDownload::parse(&word))
                .unwrap_or_default(),
            call_devices: crate::CallDevices {
                camera: read_text(&path, CALL_CAMERA_KEY),
                microphone: read_text(&path, CALL_MICROPHONE_KEY),
                speaker: read_text(&path, CALL_SPEAKER_KEY),
            },
            path,
            persist_pending: false,
            persist_epoch: 0,
            latest_persist: Arc::new(AtomicU64::new(0)),
            persist_lock: Arc::new(Mutex::new(())),
            in_memory: false,
            mutes: ChatMutes::in_memory(),
            whatsapp_helper,
            signal_helper,
            signal_notice_version,
            whatsapp_gate_version,
            extra_accounts,
            account_order,
            recent_emoji,
        }
    }

    /// Settings that start at System and never read or write a file. A
    /// theme change stays in memory.
    #[must_use]
    pub fn in_memory() -> Self {
        Self {
            theme: ThemeMode::System,
            notifications: true,
            notification_preview: true,
            rail_collapsed: false,
            inbox_all: false,
            send_typing: true,
            link_previews: true,
            unread_badge: true,
            local_control: false,
            local_control_ui: false,
            local_control_send: false,
            person_colors: false,
            media_download: crate::MediaDownload::default(),
            call_devices: crate::CallDevices::default(),
            path: PathBuf::new(),
            persist_pending: false,
            persist_epoch: 0,
            latest_persist: Arc::new(AtomicU64::new(0)),
            persist_lock: Arc::new(Mutex::new(())),
            in_memory: true,
            mutes: ChatMutes::in_memory(),
            whatsapp_helper: None,
            signal_helper: None,
            signal_notice_version: 0,
            whatsapp_gate_version: 0,
            extra_accounts: Vec::new(),
            account_order: Vec::new(),
            recent_emoji: Vec::new(),
        }
    }

    /// The Signal notice copy the user accepted. `0` means none.
    #[must_use]
    pub const fn signal_notice_version(&self) -> u64 {
        self.signal_notice_version
    }

    /// Remember which Signal notice copy the user accepted. `0` clears it.
    /// Disk persist is queued.
    pub fn set_signal_notice_version(&mut self, version: u64) {
        if self.signal_notice_version != version {
            self.signal_notice_version = version;
            self.persist_pending = true;
        }
    }

    /// The accounts after account 0 of each protocol, in the order the
    /// user added them.
    #[must_use]
    pub fn extra_accounts(&self) -> &[thinwire_protocol::ProtocolId] {
        &self.extra_accounts
    }

    /// The accounts in the order of the sidebar. Empty: the user moved no
    /// account, and the sidebar has the order of the build.
    #[must_use]
    pub fn account_order(&self) -> &[thinwire_protocol::ProtocolId] {
        &self.account_order
    }

    /// Remember the order of the sidebar. Disk persist is queued.
    pub fn set_account_order(&mut self, order: Vec<thinwire_protocol::ProtocolId>) {
        if self.account_order != order {
            self.account_order = order;
            self.persist_pending = true;
        }
    }

    /// The emoji that the user picked last in the emoji picker, the newest
    /// first.
    #[must_use]
    pub fn recent_emoji(&self) -> &[String] {
        &self.recent_emoji
    }

    /// Put `emoji` first in the recent emoji. The list keeps
    /// [`RECENT_EMOJI_MAX`] at most. A text that is not one short word with
    /// no letter and no digit changes nothing. Disk persist is queued.
    pub fn use_emoji(&mut self, emoji: &str) {
        if !storable_emoji(emoji)
            || self
                .recent_emoji
                .first()
                .is_some_and(|first| first == emoji)
        {
            return;
        }
        self.recent_emoji.retain(|known| known != emoji);
        self.recent_emoji.insert(0, emoji.to_owned());
        self.recent_emoji.truncate(RECENT_EMOJI_MAX);
        self.persist_pending = true;
    }

    /// Remember one more account. Account 0 and a known account change
    /// nothing. Disk persist is queued.
    pub fn add_extra_account(&mut self, account: thinwire_protocol::ProtocolId) {
        if account.slot() == 0 || self.extra_accounts.contains(&account) {
            return;
        }
        self.extra_accounts.push(account);
        self.persist_pending = true;
    }

    /// Forget one account. Its keychain values and files stay.
    pub fn remove_extra_account(&mut self, account: thinwire_protocol::ProtocolId) {
        let before = self.extra_accounts.len();
        self.extra_accounts.retain(|known| *known != account);
        if self.extra_accounts.len() != before {
            self.persist_pending = true;
        }
    }

    /// The WhatsApp ban gate copy the user accepted. `0` means none.
    #[must_use]
    pub const fn whatsapp_gate_version(&self) -> u64 {
        self.whatsapp_gate_version
    }

    /// Remember which WhatsApp ban gate copy the user accepted. `0` clears
    /// it. Disk persist is queued.
    pub fn set_whatsapp_gate_version(&mut self, version: u64) {
        if self.whatsapp_gate_version != version {
            self.whatsapp_gate_version = version;
            self.persist_pending = true;
        }
    }

    /// The path of the WhatsApp helper program from the settings file, if
    /// the user set one. The app looks next to its own binary first.
    #[must_use]
    pub fn whatsapp_helper(&self) -> Option<&std::path::Path> {
        self.whatsapp_helper.as_deref()
    }

    /// The path of the Signal helper program from the settings file, if the
    /// user set one. The app looks next to its own binary first.
    #[must_use]
    pub fn signal_helper(&self) -> Option<&std::path::Path> {
        self.signal_helper.as_deref()
    }

    #[must_use]
    pub const fn theme(&self) -> ThemeMode {
        self.theme
    }

    /// Update the in-memory mode immediately. Disk persist is queued.
    pub fn set_theme(&mut self, theme: ThemeMode) {
        if self.theme == theme && !self.persist_pending {
            return;
        }
        self.theme = theme;
        self.persist_pending = true;
    }

    #[must_use]
    pub const fn notifications(&self) -> bool {
        self.notifications
    }

    #[must_use]
    pub const fn notification_preview(&self) -> bool {
        self.notification_preview
    }

    /// Turn desktop notifications on or off. Disk persist is queued.
    pub fn set_notifications(&mut self, on: bool) {
        if self.notifications != on {
            self.notifications = on;
            self.persist_pending = true;
        }
    }

    /// Show or hide the message text in notifications. Disk persist is queued.
    pub fn set_notification_preview(&mut self, on: bool) {
        if self.notification_preview != on {
            self.notification_preview = on;
            self.persist_pending = true;
        }
    }

    /// The other people of a chat see when the user types.
    #[must_use]
    pub const fn send_typing(&self) -> bool {
        self.send_typing
    }

    /// The camera, the microphone, and the speaker of calls.
    #[must_use]
    pub const fn call_devices(&self) -> &crate::CallDevices {
        &self.call_devices
    }

    /// Use another device for calls. Disk persist is queued.
    pub fn set_call_device(&mut self, kind: crate::CallDeviceKind, device: Option<String>) {
        // The file has one line for each value.
        let device = device.filter(|name| !name.is_empty() && !name.contains(char::is_control));
        let slot = self.call_devices.slot(kind);
        if *slot != device {
            *slot = device;
            self.persist_pending = true;
        }
    }

    /// The app makes a card for a link with no card from its protocol. The
    /// fetch shows the IP address of the user to the site.
    #[must_use]
    pub const fn link_previews(&self) -> bool {
        self.link_previews
    }

    /// Turn the link cards of the app on or off. Disk persist is queued.
    pub fn set_link_previews(&mut self, on: bool) {
        if self.link_previews != on {
            self.link_previews = on;
            self.persist_pending = true;
        }
    }

    /// Send the typing state, or stop. Disk persist is queued.
    pub fn set_send_typing(&mut self, on: bool) {
        if self.send_typing != on {
            self.send_typing = on;
            self.persist_pending = true;
        }
    }

    /// The Dock or the launcher shows the unread count (#513).
    #[must_use]
    pub const fn unread_badge(&self) -> bool {
        self.unread_badge
    }

    /// Show the unread count, or hide it. Disk persist is queued.
    pub fn set_unread_badge(&mut self, on: bool) {
        if self.unread_badge != on {
            self.unread_badge = on;
            self.persist_pending = true;
        }
    }

    /// The control endpoint answers the CLI and the MCP server (ADR 0016).
    #[must_use]
    pub const fn local_control(&self) -> bool {
        self.local_control
    }

    /// Turn the control endpoint on or off. Disk persist is queued.
    pub fn set_local_control(&mut self, on: bool) {
        if self.local_control != on {
            self.local_control = on;
            self.persist_pending = true;
        }
    }

    /// Programs of this user can use the window (ADR 0017). This is the
    /// stored switch: it acts only with [`Self::local_control`] on.
    #[must_use]
    pub const fn local_control_ui(&self) -> bool {
        self.local_control_ui
    }

    /// Turn window control on or off. Disk persist is queued.
    pub fn set_local_control_ui(&mut self, on: bool) {
        if self.local_control_ui != on {
            self.local_control_ui = on;
            self.persist_pending = true;
        }
    }

    /// Programs of this user can send messages (ADR 0018). This is the
    /// stored switch: it acts only with [`Self::local_control`] on.
    #[must_use]
    pub const fn local_control_send(&self) -> bool {
        self.local_control_send
    }

    /// Turn sends of programs on or off. Disk persist is queued.
    pub fn set_local_control_send(&mut self, on: bool) {
        if self.local_control_send != on {
            self.local_control_send = on;
            self.persist_pending = true;
        }
    }

    /// Each other person of a chat has a bubble color.
    #[must_use]
    pub const fn person_colors(&self) -> bool {
        self.person_colors
    }

    /// When photos and videos download with no click.
    #[must_use]
    pub const fn media_download(&self) -> crate::MediaDownload {
        self.media_download
    }

    /// Change when photos and videos download by themselves. Disk persist is
    /// queued.
    pub fn set_media_download(&mut self, value: crate::MediaDownload) {
        if self.media_download != value {
            self.media_download = value;
            self.persist_pending = true;
        }
    }

    /// One bubble color for each person, or one for all other people. Disk
    /// persist is queued.
    pub fn set_person_colors(&mut self, on: bool) {
        if self.person_colors != on {
            self.person_colors = on;
            self.persist_pending = true;
        }
    }

    /// The account sidebar shows only the account icons.
    #[must_use]
    pub const fn rail_collapsed(&self) -> bool {
        self.rail_collapsed
    }

    /// Collapse or expand the account sidebar. Disk persist is queued.
    pub fn set_rail_collapsed(&mut self, collapsed: bool) {
        if self.rail_collapsed != collapsed {
            self.rail_collapsed = collapsed;
            self.persist_pending = true;
        }
    }

    /// The chat list shows the chats of every account.
    #[must_use]
    pub const fn inbox_all(&self) -> bool {
        self.inbox_all
    }

    /// Keep the last choice of the chat list: every account, or one
    /// account. Disk persist is queued.
    pub fn set_inbox_all(&mut self, all: bool) {
        if self.inbox_all != all {
            self.inbox_all = all;
            self.persist_pending = true;
        }
    }

    /// The notification level of each chat in thinwire.
    #[must_use]
    pub const fn chat_mutes(&self) -> &ChatMutes {
        &self.mutes
    }

    /// Set the notification level of a chat. Returns `true` when it changed.
    /// Disk persist is queued.
    pub fn set_notify_level(
        &mut self,
        protocol: ProtocolId,
        conversation_id: &str,
        level: NotifyLevel,
    ) -> bool {
        self.mutes.set(protocol, conversation_id, level)
    }

    /// The chat `from` has the id `to` now: its thinwire level goes with it.
    pub fn move_chat_mute(&mut self, protocol: ProtocolId, from: &str, to: &str) {
        self.mutes.move_chat(protocol, from, to);
    }

    /// Drop every thinwire level of `protocol`: its account ended for good
    /// (#153 review). Disk persist is queued.
    pub fn forget_chat_mutes(&mut self, protocol: ProtocolId) {
        self.mutes.forget(protocol);
    }

    /// Take the latest queued write of the muted chats. The UI thread must
    /// `spawn_blocking` this.
    #[must_use]
    pub fn take_mutes_job(&mut self) -> Option<PersistJob> {
        self.mutes.take_persist_job()
    }

    /// Take the latest queued write. The UI thread must `spawn_blocking` this.
    #[must_use]
    pub fn take_persist_job(&mut self) -> Option<PersistJob> {
        if !std::mem::take(&mut self.persist_pending) || self.in_memory {
            return None;
        }
        self.persist_epoch = self.persist_epoch.saturating_add(1);
        self.latest_persist
            .store(self.persist_epoch, Ordering::Release);
        Some(PersistJob {
            path: self.path.clone(),
            contents: self.render(),
            epoch: self.persist_epoch,
            latest: Arc::clone(&self.latest_persist),
            write_lock: Arc::clone(&self.persist_lock),
            private: false,
        })
    }

    #[cfg(test)]
    fn persist_now(&mut self) -> Result<(), std::io::Error> {
        self.persist_pending = false;
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&self.path, self.render())
    }

    fn render(&self) -> String {
        let mut text = format!(
            "# thinwire settings. Missing file means System theme, notifications on.\ntheme = {}\nnotifications = {}\nnotification_preview = {}\n",
            self.theme.as_str(),
            self.notifications,
            self.notification_preview,
        );
        if self.rail_collapsed {
            text.push_str(&format!("{RAIL_COLLAPSED_KEY} = true\n"));
        }
        if self.inbox_all {
            text.push_str(&format!("{INBOX_ALL_KEY} = true\n"));
        }
        if !self.send_typing {
            text.push_str(&format!("{SEND_TYPING_KEY} = false\n"));
        }
        if !self.link_previews {
            text.push_str(&format!("{LINK_PREVIEWS_KEY} = false\n"));
        }
        if !self.unread_badge {
            text.push_str(&format!("{UNREAD_BADGE_KEY} = false\n"));
        }
        if self.local_control {
            text.push_str(&format!("{LOCAL_CONTROL_KEY} = true\n"));
        }
        if self.local_control_ui {
            text.push_str(&format!("{LOCAL_CONTROL_UI_KEY} = true\n"));
        }
        if self.local_control_send {
            text.push_str(&format!("{LOCAL_CONTROL_SEND_KEY} = true\n"));
        }
        if self.person_colors {
            text.push_str(&format!("{PERSON_COLORS_KEY} = true\n"));
        }
        if self.media_download != crate::MediaDownload::default() {
            text.push_str(&format!(
                "{MEDIA_DOWNLOAD_KEY} = \"{}\"\n",
                self.media_download.as_str()
            ));
        }
        for (key, device) in [
            (CALL_CAMERA_KEY, &self.call_devices.camera),
            (CALL_MICROPHONE_KEY, &self.call_devices.microphone),
            (CALL_SPEAKER_KEY, &self.call_devices.speaker),
        ] {
            if let Some(device) = device {
                text.push_str(&format!("{key} = \"{}\"\n", escape_toml(device)));
            }
        }
        if self.signal_notice_version != 0 {
            text.push_str(&format!(
                "{SIGNAL_NOTICE_VERSION_KEY} = {}\n",
                self.signal_notice_version
            ));
        }
        if self.whatsapp_gate_version != 0 {
            text.push_str(&format!(
                "{WHATSAPP_GATE_VERSION_KEY} = {}\n",
                self.whatsapp_gate_version
            ));
        }
        if !self.extra_accounts.is_empty() {
            let keys: Vec<String> = self
                .extra_accounts
                .iter()
                .map(|account| account.key())
                .collect();
            text.push_str(&format!("{ACCOUNTS_KEY} = \"{}\"\n", keys.join(",")));
        }
        if !self.account_order.is_empty() {
            let keys: Vec<String> = self
                .account_order
                .iter()
                .map(|account| account.key())
                .collect();
            text.push_str(&format!("{ACCOUNT_ORDER_KEY} = \"{}\"\n", keys.join(",")));
        }
        if !self.recent_emoji.is_empty() {
            text.push_str(&format!(
                "{RECENT_EMOJI_KEY} = \"{}\"\n",
                self.recent_emoji.join(",")
            ));
        }
        // Keep the helper paths of the user when another setting changes.
        for (key, path) in [
            (WHATSAPP_HELPER_KEY, &self.whatsapp_helper),
            (SIGNAL_HELPER_KEY, &self.signal_helper),
        ] {
            if let Some(path) = path {
                text.push_str(&format!(
                    "{key} = \"{}\"\n",
                    escape_toml(&path.to_string_lossy())
                ));
            }
        }
        text
    }
}

fn default_path() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("thinwire")
        .join("settings.toml")
}

/// A `key = <integer>` line. Anything else is `None`.
fn read_u64(path: &std::path::Path, wanted: &str) -> Option<u64> {
    let contents = fs::read_to_string(path).ok()?;
    contents.lines().find_map(|line| {
        let (key, value) = line.trim().split_once('=')?;
        if key.trim() != wanted {
            return None;
        }
        value.trim().parse().ok()
    })
}

/// The `accounts = "telegram#1,whatsapp#2"` line. A name that is not an
/// account after account 0 is skipped.
/// The account names of the line `wanted`. A bad name and a repeat are
/// skipped. `first_accounts`: account 0 of a protocol is a valid name.
fn read_accounts(
    path: &std::path::Path,
    wanted: &str,
    first_accounts: bool,
) -> Vec<thinwire_protocol::ProtocolId> {
    let Ok(contents) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let Some(value) = contents.lines().find_map(|line| {
        let (key, value) = line.trim().split_once('=')?;
        (key.trim() == wanted).then(|| value.trim().trim_matches('"').to_owned())
    }) else {
        return Vec::new();
    };
    let mut accounts = Vec::new();
    for name in value.split(',') {
        if let Some(account) = thinwire_protocol::ProtocolId::from_key(name.trim())
            && (first_accounts || account.slot() > 0)
            && !accounts.contains(&account)
        {
            accounts.push(account);
        }
    }
    accounts
}

/// A text that the recent emoji can keep: short, with no space, no letter,
/// no digit, and no character that has a meaning in the settings line.
fn storable_emoji(emoji: &str) -> bool {
    !emoji.is_empty()
        && emoji.len() <= EMOJI_MAX_BYTES
        && !emoji.chars().any(|c| {
            c.is_whitespace()
                || c.is_control()
                || c.is_alphanumeric()
                || matches!(c, '"' | '\\' | ',' | '\'' | '#' | '=')
        })
}

/// The `recent_emoji = "👍,🎉"` line, the newest first. A bad entry and a
/// repeat are skipped.
fn read_recent_emoji(path: &std::path::Path) -> Vec<String> {
    let Ok(contents) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let Some(value) = contents.lines().find_map(|line| {
        let (key, value) = line.trim().split_once('=')?;
        (key.trim() == RECENT_EMOJI_KEY).then(|| value.trim().trim_matches('"').to_owned())
    }) else {
        return Vec::new();
    };
    let mut recent: Vec<String> = Vec::new();
    for emoji in value.split(',').map(str::trim) {
        if storable_emoji(emoji)
            && recent.len() < RECENT_EMOJI_MAX
            && !recent.iter().any(|known| known == emoji)
        {
            recent.push(emoji.to_owned());
        }
    }
    recent
}

/// A `key = "text"` line. An empty value is `None`.
fn read_text(path: &std::path::Path, wanted: &str) -> Option<String> {
    read_path(path, wanted).and_then(|value| value.into_os_string().into_string().ok())
}

/// The raw value of a `key = value` line, with its quotes.
fn read_word(path: &std::path::Path, wanted: &str) -> Option<String> {
    let contents = fs::read_to_string(path).ok()?;
    contents.lines().find_map(|line| {
        let (key, value) = line.trim().split_once('=')?;
        (key.trim() == wanted).then(|| value.trim().to_string())
    })
}

/// A `key = true|false` line. Anything else is `None`.
fn read_bool(path: &std::path::Path, wanted: &str) -> Option<bool> {
    let contents = fs::read_to_string(path).ok()?;
    contents.lines().find_map(|line| {
        let (key, value) = line.trim().split_once('=')?;
        if key.trim() != wanted {
            return None;
        }
        match value.trim() {
            "true" => Some(true),
            "false" => Some(false),
            _ => None,
        }
    })
}

/// A `key = "path"` line: a TOML basic string or a literal string
/// (`'path'`). An empty or a bare value is `None`.
fn read_path(path: &std::path::Path, wanted: &str) -> Option<PathBuf> {
    let contents = fs::read_to_string(path).ok()?;
    contents.lines().find_map(|line| {
        let (key, value) = line.trim().split_once('=')?;
        if key.trim() != wanted {
            return None;
        }
        let value = value.trim();
        let text = if let Some(literal) = value
            .strip_prefix('\'')
            .and_then(|rest| rest.strip_suffix('\''))
        {
            literal.to_owned()
        } else {
            unescape_toml(value.strip_prefix('"')?.strip_suffix('"')?)
        };
        (!text.is_empty()).then(|| PathBuf::from(text))
    })
}

/// Escape a value for a TOML basic string: backslash and double quote.
fn escape_toml(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Undo [`escape_toml`].
fn unescape_toml(value: &str) -> String {
    let mut text = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            text.extend(chars.next());
        } else {
            text.push(ch);
        }
    }
    text
}

fn read_theme(path: &std::path::Path) -> Option<ThemeMode> {
    let contents = fs::read_to_string(path).ok()?;
    for line in contents.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (key, value) = line.split_once('=')?;
        if key.trim() == "theme" {
            return ThemeMode::parse(value);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    fn temp_settings_path() -> PathBuf {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir()
            .join("thinwire-theme-tests")
            .join(format!("{}-{n}", std::process::id()))
            .join("settings.toml")
    }

    /// ADR 0013: a setting can name the path of the WhatsApp helper. Only
    /// the file sets it, and a write of another setting keeps it.
    #[test]
    fn the_whatsapp_helper_path_is_read_and_survives_a_write() {
        let path = temp_settings_path();
        fs::create_dir_all(path.parent().expect("parent")).expect("dir");
        for (line, want) in [
            (
                "whatsapp_helper = \"/opt/thinwire/thinwire-whatsapp-helper\"",
                "/opt/thinwire/thinwire-whatsapp-helper",
            ),
            (
                "whatsapp_helper = 'C:\\Tools\\thinwire-whatsapp-helper.exe'",
                "C:\\Tools\\thinwire-whatsapp-helper.exe",
            ),
            (
                "whatsapp_helper = \"C:\\\\Tools\\\\helper \\\"x\\\".exe\"",
                "C:\\Tools\\helper \"x\".exe",
            ),
        ] {
            fs::write(&path, format!("theme = dark\n{line}\n")).expect("write");
            let mut settings = Settings::load_from(path.clone());
            assert_eq!(settings.whatsapp_helper(), Some(std::path::Path::new(want)));
            settings.set_theme(ThemeMode::Light);
            settings.persist_now().expect("persist");
            let again = Settings::load_from(path.clone());
            assert_eq!(again.theme(), ThemeMode::Light);
            assert_eq!(
                again.whatsapp_helper(),
                Some(std::path::Path::new(want)),
                "the path survives a write: {line}"
            );
        }
        for line in [
            "whatsapp_helper = \"\"",
            "whatsapp_helper = bare",
            "theme = dark",
        ] {
            fs::write(&path, format!("{line}\n")).expect("write");
            assert_eq!(Settings::load_from(path.clone()).whatsapp_helper(), None);
        }
        assert_eq!(Settings::in_memory().whatsapp_helper(), None);
    }

    #[test]
    fn missing_file_is_system() {
        let path = temp_settings_path();
        assert!(!path.exists());
        let settings = Settings::load_from(path);
        assert_eq!(settings.theme(), ThemeMode::System);
    }

    #[test]
    fn corrupt_or_unknown_theme_is_system() {
        let path = temp_settings_path();
        fs::create_dir_all(path.parent().expect("parent")).expect("dir");
        fs::write(&path, "theme = rainbow\n").expect("write");
        assert_eq!(Settings::load_from(path).theme(), ThemeMode::System);
    }

    #[test]
    fn persist_round_trip() {
        let path = temp_settings_path();
        let mut settings = Settings::load_from(path.clone());
        assert_eq!(settings.theme(), ThemeMode::System);
        settings.set_theme(ThemeMode::Dark);
        settings.persist_now().expect("save dark");
        assert_eq!(Settings::load_from(path.clone()).theme(), ThemeMode::Dark);
        settings.set_theme(ThemeMode::Light);
        settings.persist_now().expect("save light");
        assert_eq!(Settings::load_from(path.clone()).theme(), ThemeMode::Light);
        settings.set_theme(ThemeMode::System);
        settings.persist_now().expect("save system");
        assert_eq!(Settings::load_from(path).theme(), ThemeMode::System);
    }

    #[test]
    fn the_signal_notice_version_persists_and_defaults_to_none() {
        let path = temp_settings_path();
        let mut settings = Settings::load_from(path.clone());
        assert_eq!(settings.signal_notice_version(), 0);
        settings.set_signal_notice_version(42);
        settings.set_theme(ThemeMode::Dark);
        settings.persist_now().expect("save");
        let loaded = Settings::load_from(path.clone());
        assert_eq!(loaded.signal_notice_version(), 42);
        assert_eq!(loaded.theme(), ThemeMode::Dark, "the theme still reads");
        settings.set_signal_notice_version(0);
        settings.persist_now().expect("clear");
        assert_eq!(Settings::load_from(path.clone()).signal_notice_version(), 0);
        let text = fs::read_to_string(&path).expect("read");
        assert!(
            !text.contains("signal_notice_version"),
            "a cleared acceptance leaves no version key"
        );
        fs::write(
            &path,
            "theme = light\nsignal_notice_version = older\nwhatsapp_helper = \"/opt/helper\"\n",
        )
        .expect("write");
        let bad = Settings::load_from(path);
        assert_eq!(
            bad.signal_notice_version(),
            0,
            "a bad value is not accepted"
        );
        assert_eq!(
            bad.whatsapp_helper(),
            Some(std::path::Path::new("/opt/helper")),
            "the helper path still reads"
        );
        assert_eq!(Settings::in_memory().signal_notice_version(), 0);
    }

    /// The order of the sidebar persists. Account 0 is a valid name there.
    #[test]
    fn the_account_order_persists() {
        use thinwire_protocol::{ProtocolId, ProtocolKind};
        let path = temp_settings_path();
        let mut settings = Settings::load_from(path.clone());
        assert!(settings.account_order().is_empty());
        let second = ProtocolId::account(ProtocolKind::Telegram, 1).expect("slot");
        let order = vec![ProtocolId::WhatsApp, second, ProtocolId::Telegram];
        settings.set_account_order(order.clone());
        settings.persist_now().expect("save");
        let text = fs::read_to_string(&path).expect("read");
        assert!(
            text.contains("account_order = \"whatsapp,telegram#1,telegram\""),
            "{text}"
        );
        let loaded = Settings::load_from(path);
        assert_eq!(loaded.account_order(), order);
        assert!(loaded.extra_accounts().is_empty(), "another key");
    }

    /// The accounts after account 0 persist in their order. A bad name is
    /// skipped, and account 0 never goes in the list.
    #[test]
    fn extra_accounts_persist_in_order() {
        use thinwire_protocol::{ProtocolId, ProtocolKind};
        let path = temp_settings_path();
        let mut settings = Settings::load_from(path.clone());
        assert!(settings.extra_accounts().is_empty());
        let second = ProtocolId::account(ProtocolKind::WhatsApp, 1).expect("slot");
        let third = ProtocolId::account(ProtocolKind::Telegram, 2).expect("slot");
        settings.add_extra_account(second);
        settings.add_extra_account(third);
        settings.add_extra_account(second);
        settings.add_extra_account(ProtocolId::Telegram);
        settings.persist_now().expect("save");
        let text = fs::read_to_string(&path).expect("read");
        assert!(
            text.contains("accounts = \"whatsapp#1,telegram#2\""),
            "{text}"
        );
        let loaded = Settings::load_from(path.clone());
        assert_eq!(loaded.extra_accounts(), [second, third]);
        settings.remove_extra_account(second);
        settings.persist_now().expect("save");
        assert_eq!(Settings::load_from(path.clone()).extra_accounts(), [third]);
        fs::write(
            &path,
            "accounts = \"telegram#1,nope#2,signal#0,telegram#99\"\n",
        )
        .expect("write");
        let read = Settings::load_from(path);
        assert_eq!(
            read.extra_accounts(),
            [ProtocolId::account(ProtocolKind::Telegram, 1).expect("slot")]
        );
    }

    #[test]
    fn the_whatsapp_gate_version_persists_and_defaults_to_none() {
        let path = temp_settings_path();
        let mut settings = Settings::load_from(path.clone());
        assert_eq!(settings.whatsapp_gate_version(), 0);
        settings.set_whatsapp_gate_version(7);
        settings.set_signal_notice_version(42);
        settings.persist_now().expect("save");
        let loaded = Settings::load_from(path.clone());
        assert_eq!(loaded.whatsapp_gate_version(), 7);
        assert_eq!(loaded.signal_notice_version(), 42, "both versions read");
        settings.set_whatsapp_gate_version(0);
        settings.persist_now().expect("clear");
        assert_eq!(Settings::load_from(path.clone()).whatsapp_gate_version(), 0);
        let text = fs::read_to_string(&path).expect("read");
        assert!(
            !text.contains("whatsapp_gate_version"),
            "a cleared acceptance leaves no version key"
        );
        assert_eq!(Settings::in_memory().whatsapp_gate_version(), 0);
    }

    #[test]
    fn notification_switches_persist_and_default_on() {
        let path = temp_settings_path();
        let mut settings = Settings::load_from(path.clone());
        assert!(settings.notifications());
        assert!(settings.notification_preview());
        settings.set_notifications(false);
        settings.set_notification_preview(false);
        settings.set_theme(ThemeMode::Dark);
        settings.persist_now().expect("save");
        let loaded = Settings::load_from(path.clone());
        assert!(!loaded.notifications());
        assert!(!loaded.notification_preview());
        assert_eq!(loaded.theme(), ThemeMode::Dark, "the theme still reads");
        fs::write(&path, "theme = light\nnotifications = maybe\n").expect("write");
        assert!(
            Settings::load_from(path).notifications(),
            "a bad value is on"
        );
    }

    /// A device name comes from the OS, so it can have a quote or a sign of
    /// the file format. `None` goes back to the default of the OS.
    #[test]
    fn the_call_devices_persist() {
        use crate::CallDeviceKind::{Camera, Microphone, Speaker};
        let path = temp_settings_path();
        let mut settings = Settings::load_from(path.clone());
        assert_eq!(settings.call_devices(), &crate::CallDevices::default());
        let odd = "Desk \"Pro\" = #1 \\ caméra";
        settings.set_call_device(Camera, Some(odd.into()));
        settings.set_call_device(Microphone, Some("Headset".into()));
        settings.set_call_device(Speaker, Some("two\nlines".into()));
        settings.persist_now().expect("save");
        let mut loaded = Settings::load_from(path.clone());
        assert_eq!(loaded.call_devices().get(Camera), Some(odd));
        assert_eq!(loaded.call_devices().get(Microphone), Some("Headset"));
        assert_eq!(loaded.call_devices().get(Speaker), None);
        loaded.set_call_device(Microphone, None);
        loaded.persist_now().expect("save");
        let again = Settings::load_from(path);
        assert_eq!(again.call_devices().get(Microphone), None);
        assert_eq!(again.call_devices().get(Camera), Some(odd));
    }

    #[test]
    fn the_recent_emoji_persist_newest_first_and_stay_short() {
        let path = temp_settings_path();
        let mut settings = Settings::load_from(path.clone());
        assert!(settings.recent_emoji().is_empty());
        settings.use_emoji("❤️");
        settings.use_emoji("👍");
        // Not an emoji: it does not go into the file.
        settings.use_emoji("a\"b");
        settings.use_emoji("");
        assert_eq!(settings.recent_emoji(), ["👍", "❤️"]);
        settings.persist_now().expect("persist");
        let mut loaded = Settings::load_from(path.clone());
        assert_eq!(loaded.recent_emoji(), ["👍", "❤️"]);
        // The newest emoji again changes nothing and writes nothing.
        loaded.use_emoji("👍");
        assert!(loaded.take_persist_job().is_none());
        // An older emoji moves to the front.
        loaded.use_emoji("❤️");
        assert_eq!(loaded.recent_emoji(), ["❤️", "👍"]);

        let flags = ["🇧🇷", "🇩🇪", "🇯🇵"];
        for index in 0..RECENT_EMOJI_MAX + 4 {
            let emoji = format!("{}{}", flags[index % 3], "\u{fe0f}".repeat(index / 3));
            loaded.use_emoji(&emoji);
        }
        assert_eq!(loaded.recent_emoji().len(), RECENT_EMOJI_MAX);
        loaded.persist_now().expect("persist");
        assert_eq!(
            Settings::load_from(path.clone()).recent_emoji(),
            loaded.recent_emoji()
        );

        std::fs::write(&path, "recent_emoji = \"👍, x,👍,,🎉\"\n").expect("write");
        assert_eq!(Settings::load_from(path).recent_emoji(), ["👍", "🎉"]);
        assert!(Settings::in_memory().recent_emoji().is_empty());
    }

    #[test]
    fn the_person_colors_switch_persists_and_defaults_off() {
        let path = temp_settings_path();
        let mut settings = Settings::load_from(path.clone());
        assert!(!settings.person_colors());
        settings.set_person_colors(true);
        settings.persist_now().expect("save");
        assert!(Settings::load_from(path.clone()).person_colors());
        settings.set_person_colors(false);
        settings.persist_now().expect("save");
        let text = fs::read_to_string(&path).expect("read");
        assert!(
            !text.contains(PERSON_COLORS_KEY),
            "the default writes no key"
        );
        assert!(!Settings::load_from(path).person_colors());
        assert!(!Settings::in_memory().person_colors());
    }

    #[test]
    fn window_control_persists_and_defaults_off() {
        let path = temp_settings_path();
        let mut settings = Settings::load_from(path.clone());
        assert!(!settings.local_control_ui());
        assert!(!Settings::in_memory().local_control_ui());
        settings.set_local_control_ui(true);
        settings.persist_now().expect("save");
        assert!(Settings::load_from(path.clone()).local_control_ui());
        settings.set_local_control_ui(false);
        settings.persist_now().expect("save");
        let text = fs::read_to_string(&path).expect("read");
        assert!(
            !text.contains(LOCAL_CONTROL_UI_KEY),
            "the default writes no key"
        );
    }

    #[test]
    fn send_control_persists_and_defaults_off() {
        let path = temp_settings_path();
        let mut settings = Settings::load_from(path.clone());
        assert!(!settings.local_control_send());
        assert!(!Settings::in_memory().local_control_send());
        settings.set_local_control_send(true);
        settings.persist_now().expect("save");
        assert!(Settings::load_from(path.clone()).local_control_send());
        settings.set_local_control_send(false);
        settings.persist_now().expect("save");
        let text = fs::read_to_string(&path).expect("read");
        assert!(
            !text.contains(LOCAL_CONTROL_SEND_KEY),
            "the default writes no key"
        );
    }

    #[test]
    fn local_control_persists_and_defaults_off() {
        let path = temp_settings_path();
        let mut settings = Settings::load_from(path.clone());
        assert!(!settings.local_control());
        assert!(!Settings::in_memory().local_control());
        settings.set_local_control(true);
        settings.persist_now().expect("save");
        assert!(Settings::load_from(path.clone()).local_control());
        settings.set_local_control(false);
        settings.persist_now().expect("save");
        let text = fs::read_to_string(&path).expect("read");
        assert!(
            !text.contains(LOCAL_CONTROL_KEY),
            "the default writes no key"
        );
    }

    #[test]
    fn the_media_download_choice_persists_and_defaults_to_unmetered() {
        let path = temp_settings_path();
        let mut settings = Settings::load_from(path.clone());
        assert_eq!(settings.media_download(), crate::MediaDownload::Unmetered);
        settings.set_media_download(crate::MediaDownload::Always);
        settings.persist_now().expect("save");
        assert_eq!(
            Settings::load_from(path.clone()).media_download(),
            crate::MediaDownload::Always
        );
        settings.set_media_download(crate::MediaDownload::Unmetered);
        settings.persist_now().expect("save");
        let text = fs::read_to_string(&path).expect("read");
        assert!(
            !text.contains(MEDIA_DOWNLOAD_KEY),
            "the default writes no key"
        );
        std::fs::write(&path, "media_download = \"never\"\n").expect("write");
        assert_eq!(
            Settings::load_from(path).media_download(),
            crate::MediaDownload::Never
        );
    }

    #[test]
    fn the_unread_badge_switch_persists_and_defaults_on() {
        let path = temp_settings_path();
        let mut settings = Settings::load_from(path.clone());
        assert!(settings.unread_badge());
        settings.set_unread_badge(false);
        settings.persist_now().expect("save");
        assert!(!Settings::load_from(path.clone()).unread_badge());
        settings.set_unread_badge(true);
        settings.persist_now().expect("save");
        let text = fs::read_to_string(&path).expect("read");
        assert!(
            !text.contains(UNREAD_BADGE_KEY),
            "the default writes no key"
        );
        assert!(Settings::load_from(path).unread_badge());
        assert!(Settings::in_memory().unread_badge());
    }

    #[test]
    fn the_link_preview_switch_persists_and_defaults_on() {
        let path = temp_settings_path();
        let mut settings = Settings::load_from(path.clone());
        assert!(settings.link_previews());
        settings.set_link_previews(false);
        settings.persist_now().expect("save");
        assert!(!Settings::load_from(path.clone()).link_previews());
        settings.set_link_previews(true);
        settings.persist_now().expect("save");
        let text = fs::read_to_string(&path).expect("read");
        assert!(
            !text.contains(LINK_PREVIEWS_KEY),
            "the default writes no key"
        );
        assert!(Settings::load_from(path).link_previews());
        assert!(Settings::in_memory().link_previews());
    }

    #[test]
    fn the_typing_switch_persists_and_defaults_on() {
        let path = temp_settings_path();
        let mut settings = Settings::load_from(path.clone());
        assert!(settings.send_typing());
        settings.set_send_typing(false);
        settings.persist_now().expect("save");
        assert!(!Settings::load_from(path.clone()).send_typing());
        settings.set_send_typing(true);
        settings.persist_now().expect("save");
        let text = fs::read_to_string(&path).expect("read");
        assert!(!text.contains(SEND_TYPING_KEY), "the default writes no key");
        assert!(Settings::load_from(path).send_typing());
        assert!(Settings::in_memory().send_typing());
    }

    #[test]
    fn the_all_chats_choice_persists_and_defaults_off() {
        let path = temp_settings_path();
        let mut settings = Settings::load_from(path.clone());
        assert!(!settings.inbox_all());
        settings.set_inbox_all(true);
        settings.persist_now().expect("save");
        assert!(Settings::load_from(path.clone()).inbox_all());
        settings.set_inbox_all(false);
        settings.persist_now().expect("save");
        let text = fs::read_to_string(&path).expect("read");
        assert!(!text.contains(INBOX_ALL_KEY), "the default writes no key");
        assert!(!Settings::load_from(path).inbox_all());
        assert!(!Settings::in_memory().inbox_all());
    }

    #[test]
    fn a_collapsed_sidebar_persists_and_defaults_off() {
        let path = temp_settings_path();
        let mut settings = Settings::load_from(path.clone());
        assert!(!settings.rail_collapsed());
        settings.set_rail_collapsed(true);
        settings.persist_now().expect("save");
        assert!(Settings::load_from(path.clone()).rail_collapsed());
        settings.set_rail_collapsed(false);
        settings.persist_now().expect("save");
        let text = fs::read_to_string(&path).expect("read");
        assert!(
            !text.contains(RAIL_COLLAPSED_KEY),
            "the default writes no key"
        );
        assert!(!Settings::load_from(path).rail_collapsed());
        assert!(!Settings::in_memory().rail_collapsed());
    }

    #[test]
    fn set_theme_is_memory_only_until_persist_job_runs() {
        let path = temp_settings_path();
        let mut settings = Settings::load_from(path.clone());
        settings.set_theme(ThemeMode::Dark);
        assert_eq!(settings.theme(), ThemeMode::Dark);
        assert!(!path.exists());
        settings.take_persist_job().expect("queued job").run();
        assert_eq!(Settings::load_from(path).theme(), ThemeMode::Dark);
    }

    #[test]
    fn stale_persist_job_does_not_overwrite_newer_theme() {
        let path = temp_settings_path();
        let mut settings = Settings::load_from(path.clone());
        settings.set_theme(ThemeMode::Dark);
        let stale = settings.take_persist_job().expect("dark job");
        settings.set_theme(ThemeMode::Light);
        let latest = settings.take_persist_job().expect("light job");
        stale.run();
        assert!(
            !path.exists() || Settings::load_from(path.clone()).theme() != ThemeMode::Dark,
            "stale Dark write must not win"
        );
        latest.run();
        assert_eq!(Settings::load_from(path).theme(), ThemeMode::Light);
    }

    #[test]
    fn overlapping_persist_jobs_that_pass_pre_io_check_commit_latest() {
        let path = temp_settings_path();
        let mut settings = Settings::load_from(path.clone());
        settings.set_theme(ThemeMode::Dark);
        let stale = settings.take_persist_job().expect("dark job");
        settings.set_theme(ThemeMode::Light);
        let latest = settings.take_persist_job().expect("light job");
        std::thread::scope(|scope| {
            scope.spawn(|| stale.run_after_naive_pre_io_check());
            scope.spawn(|| latest.run_after_naive_pre_io_check());
        });
        assert_eq!(Settings::load_from(path).theme(), ThemeMode::Light);
    }
}
