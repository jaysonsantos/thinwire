//! Discord bot/OAuth guild inbox. User-account self-bots are refused.
//!
//! Feature `discord-bot` compiles the twilight bot HTTP backend. With a bot
//! token in the vault, the adapter lists guild channels that the bot can read,
//! loads recent history, and sends as the bot. Every HTTP call runs in a tokio
//! task on the adapter worker. No gateway is opened yet. Default builds stay
//! "not ready" and do not compile an HTTP client.

#[cfg(any(test, feature = "discord-bot"))]
mod api;
#[cfg(feature = "discord-bot")]
mod download;
#[cfg(test)]
mod fake_api;
#[cfg(any(test, feature = "discord-bot"))]
mod inbox;
mod install;
#[cfg(any(test, feature = "discord-bot"))]
mod permissions;
#[cfg(any(test, feature = "discord-bot"))]
mod session;
mod token;

/// The folder of the audio files and the video clips of the player. Every Discord account uses
/// it: a file name is the handle of one message. A test writes in the temp
/// folder, never in the cache folder of the user. Each test thread has its
/// own folder: the tests of one process run at the same time, and the start
/// of one adapter must not delete the file that another test writes (#542).
#[cfg(any(test, feature = "discord-bot"))]
fn voice_dir() -> Result<std::path::PathBuf, ()> {
    if cfg!(test) {
        return Ok(std::env::temp_dir()
            .join("thinwire-discord-voice-tests")
            .join(format!(
                "{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            )));
    }
    dirs::cache_dir()
        .map(|dir| dir.join("thinwire").join("discord").join("voice"))
        .ok_or(())
}
#[cfg(feature = "discord-bot")]
mod twilight;

use std::fmt;
use std::sync::Arc;

use super::adapter::{
    AccountState, AdapterCommand, AdapterError, AdapterStatus, DiscordAuthMode, EventTx,
    ProtocolAdapter, ProtocolCapabilities, ProtocolId, SupportClass, emit_account,
    emit_send_rejected, emit_status,
};
use token::authorization_token;

pub use install::DiscordOAuthInstall;
pub use token::{
    DISCORD_SECRET_BOT_TOKEN, DISCORD_SECRET_SERVICE, DiscordSecretVault, MemoryDiscordVault,
};

#[cfg(not(feature = "discord-bot"))]
const CAPABILITY_DETAIL: &str = "Bot/OAuth inbox only. Not ready in this build. Enable feature discord-bot. No user-account self-bots or personal DMs.";

#[cfg(feature = "discord-bot")]
const CAPABILITY_DETAIL: &str = "Bot/OAuth guild inbox (twilight HTTP). Lists guild channels the bot can read, loads recent history, and sends as the bot. No gateway yet. No user-account self-bots or personal DMs.";

const NOT_READY_DETAIL: &str = "Discord bot inbox is not ready in this build. Enable feature discord-bot. No user-account client is compiled.";

const NOT_READY_REASON: &str = "Discord bot inbox is not ready in this build";

/// The status line after the user unlinked the account.
const UNLINKED_DETAIL: &str = "Discord is unlinked. The bot token was removed from the keychain.";

#[cfg(any(test, feature = "discord-bot"))]
const NOT_CONNECTED_REASON: &str =
    "Discord bot inbox is not connected. Store a bot token, then connect";

const SELF_BOT_REFUSAL: &str = "Discord user-account / self-bot automation is refused. Bot/OAuth only. License-clean crates do not grant Discord permission to automate a personal account.";

const USER_TOKEN_REFUSAL: &str = "Discord user-account tokens are refused. A Bearer prefix does not prove application or bot provenance or the bot scope, so it is not sent. The keychain slot accepts a bot token.";

/// Refusal for a conversation id that is not in the last guild channel list.
#[cfg(any(test, feature = "discord-bot"))]
const UNKNOWN_CHANNEL_REFUSAL: &str = "That Discord conversation is not a guild channel the bot can read. Direct messages are out of scope.";

/// Detail fragment present only after a bot token was accepted.
const BOT_TOKEN_PRESENT: &str = "bot token is in the OS keychain";
/// Detail fragment for a feature-on connect that has no token yet.
#[cfg(any(test, feature = "discord-bot"))]
const BOT_TOKEN_MISSING: &str = "bot token is not in the OS keychain";

const CAPABILITIES: ProtocolCapabilities = ProtocolCapabilities {
    id: ProtocolId::Discord,
    support: SupportClass::Constrained,
    short_label: "Constrained · bot inbox only",
    detail: CAPABILITY_DETAIL,
    official_api: true,
    allows_user_account_automation: false,
    sends_text: cfg!(feature = "discord-bot"),
    pages_history: true,
    sends_media: cfg!(feature = "discord-bot"),
    // The bot replies, reacts, edits, and deletes its own messages. Discord
    // has no delete for one account only.
    message_actions: crate::MessageActions {
        reply: cfg!(feature = "discord-bot"),
        react: cfg!(feature = "discord-bot"),
        delete_for_me: false,
        delete_for_everyone: cfg!(feature = "discord-bot"),
        one_reaction: false,
        edit: cfg!(feature = "discord-bot"),
        forward: false,
    },
    // The bot shows that it types. A member who types does not show yet: it
    // needs the gateway (#487, #526).
    typing: cfg!(feature = "discord-bot"),
    mentions: false,
    finds_mentions: false,
    message_search: false,
    mark_read: true,
    calls: false,
    adapter_call_sound: false,
    voice_calls_only: false,
};

/// Builds the bot HTTP backend from an accepted token. Runs on the tokio worker.
#[cfg(any(test, feature = "discord-bot"))]
type BackendFactory = Box<dyn Fn(String) -> Arc<dyn api::DiscordApi> + Send>;

/// Constrained Discord adapter. Never starts a user-account client.
pub struct DiscordAdapter {
    secrets: Arc<dyn DiscordSecretVault>,
    #[cfg(any(test, feature = "discord-bot"))]
    backend: Option<BackendFactory>,
    #[cfg(any(test, feature = "discord-bot"))]
    session: Option<session::Session>,
    /// Owner retired with no successor while a send is still in flight.
    /// Shutdown waits for it. A later session drops the handle; send tasks
    /// keep that owner alive until their results arrive (Codex r4139277704).
    #[cfg(any(test, feature = "discord-bot"))]
    retiring: Option<session::Session>,
    /// Session number. It moves when a session stops and when one starts,
    /// as the old live counter did. Pending row ids carry it, so they stay
    /// unique across sessions and keep their form.
    #[cfg(any(test, feature = "discord-bot"))]
    generation: u64,
    /// The id of the newest connect or disconnect attempt, shared with the
    /// owners. See `session::ActiveSession`.
    #[cfg(any(test, feature = "discord-bot"))]
    active: session::ActiveSession,
    /// Every send still in flight for this account. See `session::AccountSends`.
    #[cfg(any(test, feature = "discord-bot"))]
    sends: session::SharedSends,
    /// The chat `ViewChat` last named. `None` means the user left Discord.
    viewed: Option<String>,
    /// Longest wait at shutdown for the sends in flight. A test makes it short.
    #[cfg(any(test, feature = "discord-bot"))]
    shutdown_limit: std::time::Duration,
}

/// Time left between the Discord shutdown and the app close limit, so
/// `Stopped` arrives before the app stops waiting (review of #157).
#[cfg(any(test, feature = "discord-bot"))]
const CLOSE_SLACK: std::time::Duration = std::time::Duration::from_millis(500);

/// Longest wait at shutdown for the sends in flight. With the owner margin
/// and the slack, it stays under the app close limit: 5 s - 0.5 s - 0.5 s.
#[cfg(any(test, feature = "discord-bot"))]
const SHUTDOWN_LIMIT: std::time::Duration = super::adapter::APP_CLOSE_LIMIT
    .saturating_sub(CLOSE_SLACK)
    .saturating_sub(session::CLOSING_MARGIN);

// The Discord shutdown, its margin, and the slack fit in the app close limit.
#[cfg(any(test, feature = "discord-bot"))]
const _: () = assert!(
    SHUTDOWN_LIMIT.as_millis() + session::CLOSING_MARGIN.as_millis() + CLOSE_SLACK.as_millis()
        <= super::adapter::APP_CLOSE_LIMIT.as_millis()
        && !SHUTDOWN_LIMIT.is_zero()
);

impl DiscordAdapter {
    #[must_use]
    pub fn new(secrets: Arc<dyn DiscordSecretVault>) -> Self {
        Self {
            secrets,
            #[cfg(feature = "discord-bot")]
            backend: Some(Box::new(|token| {
                Arc::new(twilight::TwilightApi::new(token)) as Arc<dyn api::DiscordApi>
            })),
            #[cfg(all(test, not(feature = "discord-bot")))]
            backend: None,
            #[cfg(any(test, feature = "discord-bot"))]
            session: None,
            #[cfg(any(test, feature = "discord-bot"))]
            retiring: None,
            #[cfg(any(test, feature = "discord-bot"))]
            generation: 0,
            #[cfg(any(test, feature = "discord-bot"))]
            active: Arc::default(),
            #[cfg(any(test, feature = "discord-bot"))]
            sends: session::shared_sends(),
            viewed: None,
            #[cfg(any(test, feature = "discord-bot"))]
            shutdown_limit: SHUTDOWN_LIMIT,
        }
    }

    /// Adapter with an injected backend. Tests pass a fake here.
    #[cfg(test)]
    fn with_backend(secrets: Arc<dyn DiscordSecretVault>, backend: BackendFactory) -> Self {
        let mut adapter = Self::new(secrets);
        adapter.backend = Some(backend);
        adapter
    }

    #[must_use]
    pub fn memory() -> Self {
        Self::new(Arc::new(MemoryDiscordVault::new()))
    }

    #[must_use]
    pub const fn capabilities() -> ProtocolCapabilities {
        CAPABILITIES
    }

    /// True when feature `discord-bot` compiled the twilight bot inbox.
    pub const fn bot_inbox_compiled() -> bool {
        cfg!(feature = "discord-bot")
    }

    /// Linked-account marker for a guild inbox.
    ///
    /// A missing-token status is not linked. The bot token must be present
    /// and the adapter must not be refused or in error.
    #[must_use]
    pub fn inbox_account_linked(status: AdapterStatus, detail: &str) -> bool {
        Self::bot_inbox_compiled()
            && !matches!(status, AdapterStatus::Refused | AdapterStatus::Error)
            && detail.contains(BOT_TOKEN_PRESENT)
    }

    /// Explicit refusal used by tests and any future connect UI.
    pub fn connect_user_account() -> Result<(), AdapterError> {
        Err(AdapterError::Refused {
            protocol: ProtocolId::Discord,
            reason: SELF_BOT_REFUSAL,
        })
    }

    fn prepared_token(&self) -> Result<Option<String>, AdapterError> {
        let Some(raw) = self.secrets.bot_token() else {
            return Ok(None);
        };
        authorization_token(&raw)
            .map(Some)
            .map_err(|()| AdapterError::Refused {
                protocol: ProtocolId::Discord,
                reason: USER_TOKEN_REFUSAL,
            })
    }

    fn connect_bot_inbox(&mut self, events: &EventTx) -> Result<(), AdapterError> {
        // Claim this attempt before the token check. A missing token, a
        // refused token, and the not-ready path then move `active` too, so a
        // delayed disconnect cannot overwrite that status (Codex r4132922561).
        #[cfg(any(test, feature = "discord-bot"))]
        let _ = self.advance_active();
        // Do not return before an account event. `advance_active` already
        // suppressed the old owner's `Unlinked`.
        let prepared = match self.prepared_token() {
            Ok(prepared) => prepared,
            Err(error) => {
                // Nothing replaces this session. A send still in flight is
                // answered, then `Unlinked` follows. The owner stays
                // reachable so shutdown waits for that send.
                #[cfg(any(test, feature = "discord-bot"))]
                if let Some(session) = self.session.take() {
                    self.retire_without_successor(session);
                }
                self.stop_session(events);
                emit_status(
                    events,
                    ProtocolId::Discord,
                    AdapterStatus::Refused,
                    error.to_string(),
                );
                // A send still in flight is answered by its owner, then
                // `Unlinked`. An idle account ends here, before that owner runs.
                #[cfg(any(test, feature = "discord-bot"))]
                {
                    let _ = self.unlink_if_idle(events);
                }
                #[cfg(not(any(test, feature = "discord-bot")))]
                emit_account(events, ProtocolId::Discord, AccountState::Unlinked);
                // One Refused. `start` and the host do not emit a second one.
                return Ok(());
            }
        };
        // The old owner hands its channels, history ids, and row texts to the
        // new one, after it handled every earlier message. A send accepted
        // after that updates the shared history and drops the shared text.
        // The second bump is the session id, as before: stop, then start.
        #[cfg(any(test, feature = "discord-bot"))]
        let session_id = self.advance_active();
        #[cfg(any(test, feature = "discord-bot"))]
        let handoff = self.session.take().map(|session| {
            let successor = (prepared.is_some() && self.backend.is_some()).then_some(session_id);
            session.retire(successor)
        });
        #[cfg(not(any(test, feature = "discord-bot")))]
        self.stop_session(events);
        #[cfg(any(test, feature = "discord-bot"))]
        if let Some(factory) = &self.backend {
            match prepared {
                None => {
                    emit_status(
                        events,
                        ProtocolId::Discord,
                        AdapterStatus::Stubbed,
                        format!(
                            "Discord bot inbox. {BOT_TOKEN_MISSING}. Store a bot token to load guild channels. Not a personal Discord client."
                        ),
                    );
                    let _ = self.unlink_if_idle(events);
                }
                Some(token) => {
                    let api = factory(token);
                    // The previous handle's strong sender would pin that owner.
                    self.retiring = None;
                    self.session = Some(session::Session::start(
                        api,
                        events,
                        session_id,
                        handoff,
                        &self.active,
                        &self.sends,
                    ));
                }
            }
            return Ok(());
        }
        drop(prepared);
        emit_status(
            events,
            ProtocolId::Discord,
            AdapterStatus::Stubbed,
            NOT_READY_DETAIL,
        );
        #[cfg(any(test, feature = "discord-bot"))]
        {
            let _ = self.unlink_if_idle(events);
        }
        #[cfg(not(any(test, feature = "discord-bot")))]
        emit_account(events, ProtocolId::Discord, AccountState::Unlinked);
        Ok(())
    }

    /// Emits `Unlinked` when no send is in flight. Returns false when one is:
    /// the owner answers it, then emits `Unlinked`.
    #[cfg(any(test, feature = "discord-bot"))]
    fn unlink_if_idle(&self, events: &EventTx) -> bool {
        match self
            .sends
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take_idle()
        {
            session::IdleEnd::Busy => false,
            session::IdleEnd::Already => true,
            session::IdleEnd::Ended => {
                emit_account(events, ProtocolId::Discord, AccountState::Unlinked);
                true
            }
        }
    }

    fn stop_session(&mut self, events: &EventTx) {
        // No successor session. A send still in flight is answered, then
        // `Unlinked` follows.
        let _ = events;
        #[cfg(any(test, feature = "discord-bot"))]
        {
            // `retire` marks the session retired before it returns, so a list
            // or history result already queued publishes nothing. No session
            // follows this stop. The owner answers a send still in flight,
            // then emits `Unlinked`.
            if let Some(session) = self.session.take() {
                self.retire_without_successor(session);
            }
            self.generation += 1;
        }
    }

    /// Retires `session` with no successor. While a send is in flight the
    /// owner stays in [`Self::retiring`], so shutdown waits for it instead of
    /// emitting `Stopped` with no session (Codex r4139277704).
    #[cfg(any(test, feature = "discord-bot"))]
    fn retire_without_successor(&mut self, session: session::Session) {
        drop(session.retire(None));
        let busy = self
            .sends
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .busy();
        if busy {
            self.retiring = Some(session);
        }
    }

    /// Stores a new generation in [`session::ActiveSession`]. An old owner's
    /// disconnect emits only while its own generation is still stored there.
    #[cfg(any(test, feature = "discord-bot"))]
    fn advance_active(&mut self) -> u64 {
        self.generation += 1;
        let id = self.generation;
        let mut newest = self
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *newest = id;
        id
    }

    #[cfg(any(test, feature = "discord-bot"))]
    fn session_mut(&mut self) -> Result<&mut session::Session, AdapterError> {
        if self.backend.is_none() {
            return Err(not_ready());
        }
        self.session.as_mut().ok_or(AdapterError::Unavailable {
            protocol: ProtocolId::Discord,
            reason: NOT_CONNECTED_REASON,
        })
    }

    #[cfg(any(test, feature = "discord-bot"))]
    fn load_chats(&mut self, events: &EventTx) -> Result<(), AdapterError> {
        let _ = events;
        self.session_mut()?.reload();
        Ok(())
    }

    #[cfg(any(test, feature = "discord-bot"))]
    fn open_chat(&mut self, conversation_id: String, events: &EventTx) -> Result<(), AdapterError> {
        let _ = events;
        self.session_mut()?.open(conversation_id)
    }

    /// `false` when no session can load an older page.
    #[cfg(any(test, feature = "discord-bot"))]
    fn load_older(&mut self, conversation_id: String, before_message_id: String) -> bool {
        self.session_mut()
            .is_ok_and(|session| session.older(conversation_id, before_message_id))
    }

    #[cfg(not(any(test, feature = "discord-bot")))]
    fn load_older(&mut self, _conversation_id: String, _before_message_id: String) -> bool {
        false
    }

    /// `false` when no session can download.
    #[cfg(any(test, feature = "discord-bot"))]
    fn download_voice(&mut self, file_id: i32) -> bool {
        self.session_mut()
            .is_ok_and(|session| session.voice(file_id))
    }

    #[cfg(not(any(test, feature = "discord-bot")))]
    fn download_voice(&mut self, _file_id: i32) -> bool {
        false
    }

    /// `false` when no session can download.
    #[cfg(any(test, feature = "discord-bot"))]
    fn download_video(&mut self, file_id: i32) -> bool {
        self.session_mut()
            .is_ok_and(|session| session.video(file_id))
    }

    #[cfg(not(any(test, feature = "discord-bot")))]
    fn download_video(&mut self, _file_id: i32) -> bool {
        false
    }

    #[cfg(any(test, feature = "discord-bot"))]
    fn send_text(
        &mut self,
        conversation_id: String,
        body: String,
        request: u64,
        reply_to: Option<&str>,
        events: &EventTx,
    ) -> Result<(), AdapterError> {
        let reply_to = reply_to.and_then(inbox::message_snowflake);
        self.session_mut()?
            .send(conversation_id, body, request, reply_to, events)
    }

    #[cfg(any(test, feature = "discord-bot"))]
    fn delete_message(
        &mut self,
        conversation_id: String,
        message_id: &str,
    ) -> Result<(), AdapterError> {
        let Some(id) = inbox::message_snowflake(message_id) else {
            return Ok(());
        };
        self.session_mut()?.delete(conversation_id, id)
    }

    #[cfg(not(any(test, feature = "discord-bot")))]
    fn delete_message(
        &mut self,
        _conversation_id: String,
        _message_id: &str,
    ) -> Result<(), AdapterError> {
        Err(not_ready())
    }

    #[cfg(any(test, feature = "discord-bot"))]
    fn edit_message(
        &mut self,
        conversation_id: String,
        message_id: &str,
        body: String,
    ) -> Result<(), AdapterError> {
        let Some(id) = inbox::message_snowflake(message_id) else {
            return Ok(());
        };
        self.session_mut()?.edit(conversation_id, id, body)
    }

    #[cfg(not(any(test, feature = "discord-bot")))]
    fn edit_message(
        &mut self,
        _conversation_id: String,
        _message_id: &str,
        _body: String,
    ) -> Result<(), AdapterError> {
        Err(not_ready())
    }

    /// Discord has no "stopped typing" call: the state ends by itself.
    #[cfg(any(test, feature = "discord-bot"))]
    fn set_typing(&mut self, conversation_id: String, typing: bool) -> Result<(), AdapterError> {
        if !typing {
            return Ok(());
        }
        self.session_mut()?.typing(conversation_id)
    }

    #[cfg(not(any(test, feature = "discord-bot")))]
    fn set_typing(&mut self, _conversation_id: String, _typing: bool) -> Result<(), AdapterError> {
        Ok(())
    }

    #[cfg(any(test, feature = "discord-bot"))]
    fn react(
        &mut self,
        conversation_id: String,
        message_id: &str,
        emoji: String,
        add: bool,
    ) -> Result<(), AdapterError> {
        let Some(id) = inbox::message_snowflake(message_id) else {
            return Ok(());
        };
        self.session_mut()?.react(conversation_id, id, emoji, add)
    }

    #[cfg(not(any(test, feature = "discord-bot")))]
    fn react(
        &mut self,
        _conversation_id: String,
        _message_id: &str,
        _emoji: String,
        _add: bool,
    ) -> Result<(), AdapterError> {
        Err(not_ready())
    }

    #[cfg(any(test, feature = "discord-bot"))]
    fn send_media(
        &mut self,
        conversation_id: String,
        body: String,
        files: Vec<crate::media::OutgoingFile>,
        request: u64,
        events: &EventTx,
    ) -> Result<(), AdapterError> {
        self.session_mut()?
            .send_media(conversation_id, body, files, request, events)
    }

    #[cfg(not(any(test, feature = "discord-bot")))]
    fn send_media(
        &mut self,
        _conversation_id: String,
        _body: String,
        _files: Vec<crate::media::OutgoingFile>,
        _request: u64,
        _events: &EventTx,
    ) -> Result<(), AdapterError> {
        Err(not_ready())
    }

    #[cfg(any(test, feature = "discord-bot"))]
    fn resend(
        &mut self,
        conversation_id: String,
        message_id: String,
        request: u64,
        events: &EventTx,
    ) -> Result<(), AdapterError> {
        self.session_mut()?
            .resend(conversation_id, message_id, request, events)
    }

    #[cfg(not(any(test, feature = "discord-bot")))]
    fn load_chats(&mut self, _events: &EventTx) -> Result<(), AdapterError> {
        Err(not_ready())
    }

    #[cfg(not(any(test, feature = "discord-bot")))]
    fn open_chat(
        &mut self,
        _conversation_id: String,
        _events: &EventTx,
    ) -> Result<(), AdapterError> {
        Err(not_ready())
    }

    #[cfg(not(any(test, feature = "discord-bot")))]
    fn send_text(
        &mut self,
        _conversation_id: String,
        _body: String,
        _request: u64,
        _reply_to: Option<&str>,
        _events: &EventTx,
    ) -> Result<(), AdapterError> {
        Err(not_ready())
    }

    #[cfg(not(any(test, feature = "discord-bot")))]
    fn resend(
        &mut self,
        _conversation_id: String,
        _message_id: String,
        _request: u64,
        _events: &EventTx,
    ) -> Result<(), AdapterError> {
        Err(not_ready())
    }

    fn drop_if_revoked(&mut self, events: &EventTx) {
        #[cfg(any(test, feature = "discord-bot"))]
        // Only after the owner queued `Unlinked`. While it is still pending,
        // the session stays: retiring it would drop that `Unlinked`. Connect
        // and Disconnect still retire through `stop_session`.
        if self
            .session
            .as_ref()
            .is_some_and(session::Session::is_revoked)
        {
            self.stop_session(events);
        }
        #[cfg(not(any(test, feature = "discord-bot")))]
        {
            let _ = (self, events);
        }
    }
}

const fn not_ready() -> AdapterError {
    AdapterError::Unavailable {
        protocol: ProtocolId::Discord,
        reason: NOT_READY_REASON,
    }
}

impl fmt::Debug for DiscordAdapter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DiscordAdapter")
            .field("bot_inbox", &Self::bot_inbox_compiled())
            .field("token", &"<redacted>")
            .finish_non_exhaustive()
    }
}

impl ProtocolAdapter for DiscordAdapter {
    fn id(&self) -> ProtocolId {
        ProtocolId::Discord
    }

    fn capabilities(&self) -> ProtocolCapabilities {
        CAPABILITIES
    }

    fn start(&mut self, events: EventTx) {
        tracing::info!(
            bot_inbox = Self::bot_inbox_compiled(),
            "discord adapter start (bot/oauth inbox; self-bots refused)"
        );
        // The audio files and the clips of an earlier run are plain files.
        #[cfg(feature = "discord-bot")]
        if let (Ok(dir), Ok(runtime)) = (voice_dir(), tokio::runtime::Handle::try_current()) {
            runtime.spawn_blocking(move || crate::voice_files::clear(&dir));
        }
        // A refused token already emitted one Refused and one Unlinked.
        let _ = self.connect_bot_inbox(&events);
    }

    /// Let in-flight sends settle, then `Stopped`. The wait is bounded so close
    /// cannot hang on a stuck request.
    fn shutdown(&mut self, events: &EventTx) {
        #[cfg(any(test, feature = "discord-bot"))]
        {
            // The owner emits `Stopped` when its sends end, or at the limit,
            // and publishes nothing after it (Codex r4130981025). `or` always
            // takes `retiring`: a live session must drop that handle, and a
            // detached owner must be the one that waits (Codex r4139277704).
            let Some(session) = self.session.take().or(self.retiring.take()) else {
                self.sends
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .stop(events);
                return;
            };
            let closing = session.shutdown(self.shutdown_limit);
            let events = events.clone();
            tokio::spawn(async move { closing.wait(&events).await });
        }
        #[cfg(not(any(test, feature = "discord-bot")))]
        super::adapter::emit_stopped(events, ProtocolId::Discord);
    }

    fn view_chat(&mut self, conversation_id: Option<&str>, events: &EventTx) {
        // While `Unlinked` is pending, the owner answers with
        // `CommandFailed`, and the viewed chat does not change.
        #[cfg(any(test, feature = "discord-bot"))]
        if let Some(session) = self.session.as_ref().filter(|session| session.is_ending()) {
            session.view(conversation_id.map(str::to_owned));
            return;
        }
        let _ = events;
        self.viewed = conversation_id.map(str::to_owned);
    }

    fn handle(&mut self, command: AdapterCommand, events: &EventTx) -> Result<(), AdapterError> {
        // A send checks revocation under the session lock and rejects in that
        // step. Dropping the session first would skip `SendRejected`.
        // `drop_if_revoked` leaves a still-pending unlink alone.
        if !matches!(
            command,
            AdapterCommand::SendText {
                protocol: ProtocolId::Discord,
                ..
            } | AdapterCommand::SendMedia {
                protocol: ProtocolId::Discord,
                ..
            } | AdapterCommand::ResendMessage {
                protocol: ProtocolId::Discord,
                ..
            }
        ) {
            self.drop_if_revoked(events);
        }
        match command {
            AdapterCommand::ConnectDiscord {
                mode: DiscordAuthMode::UserAccount,
            } => {
                // A refused connect is still an attempt. A delayed disconnect
                // must not overwrite the refusal (Codex r4132922561).
                #[cfg(any(test, feature = "discord-bot"))]
                {
                    let _ = self.advance_active();
                    if let Some(session) = self.session.take() {
                        self.retire_without_successor(session);
                    }
                    let _ = self.unlink_if_idle(events);
                }
                #[cfg(not(any(test, feature = "discord-bot")))]
                emit_account(events, ProtocolId::Discord, AccountState::Unlinked);
                Self::connect_user_account()
            }
            AdapterCommand::ConnectDiscord {
                mode: DiscordAuthMode::Bot | DiscordAuthMode::OAuth,
            }
            | AdapterCommand::Connect {
                protocol: ProtocolId::Discord,
            } => self.connect_bot_inbox(events),
            command @ (AdapterCommand::Disconnect {
                protocol: ProtocolId::Discord,
            }
            | AdapterCommand::Unlink {
                protocol: ProtocolId::Discord,
            }) => {
                // An unlink is a disconnect that also removes the bot token:
                // from the vault now, and from the keychain at the flush.
                let unlink = matches!(command, AdapterCommand::Unlink { .. });
                if unlink {
                    self.secrets.set_bot_token("");
                    crate::adapter::emit_flush_secrets(events);
                }
                let detail = if unlink {
                    UNLINKED_DETAIL
                } else if Self::bot_inbox_compiled() {
                    "Discord bot inbox disconnected."
                } else {
                    NOT_READY_DETAIL
                };
                // A live session emits the disconnected state from its
                // owner, after the work in flight, so no event of it comes
                // later (Codex r4131954091).
                #[cfg(any(test, feature = "discord-bot"))]
                if let Some(session) = self.session.take() {
                    let attempt = self.advance_active();
                    session.disconnect(detail, attempt, events);
                    return Ok(());
                }
                self.stop_session(events);
                // No owner will emit, but a previous owner's disconnect may
                // still be queued. Move `active` so it cannot overwrite this.
                #[cfg(any(test, feature = "discord-bot"))]
                let _ = self.advance_active();
                emit_status(events, ProtocolId::Discord, AdapterStatus::Stubbed, detail);
                #[cfg(any(test, feature = "discord-bot"))]
                {
                    let _ = self.unlink_if_idle(events);
                }
                #[cfg(not(any(test, feature = "discord-bot")))]
                emit_account(events, ProtocolId::Discord, AccountState::Unlinked);
                Ok(())
            }
            AdapterCommand::LoadChats {
                protocol: ProtocolId::Discord,
            } => self.load_chats(events),
            AdapterCommand::OpenChat {
                protocol: ProtocolId::Discord,
                conversation_id,
            } => self.open_chat(conversation_id, events),
            AdapterCommand::LoadOlderMessages {
                protocol: ProtocolId::Discord,
                conversation_id,
                before_message_id,
                ..
            } => {
                if !self.load_older(conversation_id.clone(), before_message_id.clone()) {
                    crate::adapter::emit_older_history_loaded(
                        events,
                        ProtocolId::Discord,
                        conversation_id,
                        before_message_id,
                        false,
                        None,
                        None,
                    );
                }
                Ok(())
            }
            AdapterCommand::SendText {
                protocol: ProtocolId::Discord,
                conversation_id,
                body,
                request,
                reply_to,
            } => self.send_text(conversation_id, body, request, reply_to.as_deref(), events),
            AdapterCommand::DeleteMessage {
                protocol: ProtocolId::Discord,
                conversation_id,
                message_id,
                ..
            } => self.delete_message(conversation_id, &message_id),
            AdapterCommand::React {
                protocol: ProtocolId::Discord,
                conversation_id,
                message_id,
                emoji,
                add,
            } => self.react(conversation_id, &message_id, emoji, add),
            AdapterCommand::EditMessage {
                protocol: ProtocolId::Discord,
                conversation_id,
                message_id,
                body,
            } => self.edit_message(conversation_id, &message_id, body),
            // The bot keeps no unread count: every row shows 0, so there
            // is nothing to clear.
            AdapterCommand::MarkRead {
                protocol: ProtocolId::Discord,
                ..
            } => Ok(()),
            // A typing state that does not go out is not an error.
            AdapterCommand::SetTyping {
                protocol: ProtocolId::Discord,
                conversation_id,
                typing,
                ..
            } => {
                let _ = self.set_typing(conversation_id, typing);
                Ok(())
            }
            AdapterCommand::SendMedia {
                protocol: ProtocolId::Discord,
                conversation_id,
                caption,
                files,
                request,
                ..
            } => {
                let result =
                    self.send_media(conversation_id.clone(), caption, files, request, events);
                // A refusal before the owner took the send still names it.
                if result.is_err() {
                    emit_send_rejected(events, ProtocolId::Discord, conversation_id, request);
                }
                result
            }
            AdapterCommand::ResendMessage {
                protocol: ProtocolId::Discord,
                conversation_id,
                message_id,
                request,
            } => self.resend(conversation_id, message_id, request, events),
            AdapterCommand::DownloadVoice {
                protocol: ProtocolId::Discord,
                file_id,
            } => {
                if !self.download_voice(file_id) {
                    let _ = events.send(crate::AdapterEvent::VoiceFailed {
                        protocol: ProtocolId::Discord,
                        file_id,
                        stop: crate::media::VoiceStop::Unplayable,
                    });
                }
                Ok(())
            }
            AdapterCommand::DownloadVideo {
                protocol: ProtocolId::Discord,
                file_id,
            } => {
                if !self.download_video(file_id) {
                    let _ = events.send(crate::AdapterEvent::VideoFailed {
                        protocol: ProtocolId::Discord,
                        file_id,
                    });
                }
                Ok(())
            }
            _ => Err(AdapterError::Unavailable {
                protocol: ProtocolId::Discord,
                reason: "command is not handled by the Discord adapter",
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::api::{RegisterPause, SendResultPause};
    use super::fake_api::{
        BOT_ID, FakeDiscordApi, GENERAL, GUILD, LOCKED_GUILD, NEWS, SECRET, VOICE,
    };
    use super::inbox::conversation_id;
    use super::*;
    use crate::AdapterEvent;
    use tokio::sync::Notify;
    use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

    const FIXTURE_TOKEN: &str = "fixture-bot-token";

    /// Waits until the session owner handled every earlier command (#138).
    /// A test that reads events right after `handle` calls this first.
    async fn settled(adapter: &DiscordAdapter) {
        if let Some(session) = &adapter.session {
            session.flush().await;
        }
    }

    fn drain(rx: &mut UnboundedReceiver<AdapterEvent>) -> Vec<AdapterEvent> {
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        events
    }

    /// Collect events until `done` matches one. Fails after two seconds.
    async fn until(
        rx: &mut UnboundedReceiver<AdapterEvent>,
        done: impl Fn(&AdapterEvent) -> bool,
    ) -> Vec<AdapterEvent> {
        let mut events = Vec::new();
        loop {
            let event = tokio::time::timeout(Duration::from_secs(2), rx.recv())
                .await
                .expect("adapter event in time")
                .expect("event channel open");
            let stop = done(&event);
            events.push(event);
            if stop {
                return events;
            }
        }
    }

    fn is_ready(event: &AdapterEvent) -> bool {
        matches!(
            event,
            AdapterEvent::Status {
                status: AdapterStatus::Ready,
                ..
            }
        )
    }

    fn fake_adapter(
        api: Arc<FakeDiscordApi>,
        token: Option<&str>,
    ) -> (DiscordAdapter, Arc<MemoryDiscordVault>) {
        let vault = Arc::new(MemoryDiscordVault::new());
        if let Some(token) = token {
            vault.set_bot_token(token);
        }
        let adapter = DiscordAdapter::with_backend(
            Arc::clone(&vault) as Arc<dyn DiscordSecretVault>,
            Box::new(move |token| {
                assert_eq!(token, FIXTURE_TOKEN, "backend gets the vault token");
                Arc::clone(&api) as Arc<dyn api::DiscordApi>
            }),
        );
        (adapter, vault)
    }

    async fn inbox_loaded(rx: &mut UnboundedReceiver<AdapterEvent>) -> Vec<AdapterEvent> {
        let mut events = until(rx, is_ready).await;
        while let Ok(Some(event)) = tokio::time::timeout(Duration::from_millis(50), rx.recv()).await
        {
            events.push(event);
        }
        events
    }

    /// Connect with the guild fixture and wait for the channel list.
    async fn connected(
        api: Arc<FakeDiscordApi>,
    ) -> (
        DiscordAdapter,
        EventTx,
        UnboundedReceiver<AdapterEvent>,
        Vec<AdapterEvent>,
    ) {
        let (mut adapter, _vault) = fake_adapter(api, Some(FIXTURE_TOKEN));
        let (tx, mut rx) = unbounded_channel();
        adapter
            .handle(
                AdapterCommand::ConnectDiscord {
                    mode: DiscordAuthMode::Bot,
                },
                &tx,
            )
            .expect("connect");
        let events = inbox_loaded(&mut rx).await;
        (adapter, tx, rx, events)
    }

    fn conversations(events: &[AdapterEvent]) -> Vec<&crate::Conversation> {
        let mut index = std::collections::HashMap::<&str, usize>::new();
        let mut rows = Vec::new();
        for event in events {
            let AdapterEvent::ConversationUpsert { conversation } = event else {
                continue;
            };
            if let Some(slot) = index.get(conversation.id.as_str()).copied() {
                rows[slot] = conversation;
            } else {
                index.insert(conversation.id.as_str(), rows.len());
                rows.push(conversation);
            }
        }
        rows
    }

    fn messages(events: &[AdapterEvent]) -> Vec<&crate::ChatMessage> {
        events
            .iter()
            .filter_map(|event| match event {
                AdapterEvent::MessageReceived { message } => Some(message),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn capabilities_forbid_user_account_automation() {
        let caps = DiscordAdapter::capabilities();
        assert_eq!(caps.support, SupportClass::Constrained);
        assert!(!caps.allows_user_account_automation);
        assert_eq!(caps.sends_text, DiscordAdapter::bot_inbox_compiled());
        assert!(caps.short_label.contains("bot inbox only"));
        assert!(!caps.detail.to_ascii_lowercase().contains("reliable"));
        assert!(caps.detail.contains("No user-account self-bots"));
        if DiscordAdapter::bot_inbox_compiled() {
            assert!(caps.detail.contains("guild channels the bot can read"));
            assert!(!caps.detail.to_ascii_lowercase().contains("not ready"));
        } else {
            assert!(caps.detail.to_ascii_lowercase().contains("not ready"));
        }
    }

    #[test]
    fn view_chat_remembers_the_channel_the_user_looks_at() {
        let (mut adapter, _vault) = fake_adapter(Arc::new(FakeDiscordApi::guild_fixture()), None);
        let (tx, _rx) = unbounded_channel();
        adapter.view_chat(Some("discord:1:2"), &tx);
        assert_eq!(adapter.viewed.as_deref(), Some("discord:1:2"));
        adapter.view_chat(None, &tx);
        assert!(adapter.viewed.is_none());
    }

    #[test]
    fn feature_off_connect_is_not_ready_without_conversations() {
        if DiscordAdapter::bot_inbox_compiled() {
            return;
        }
        let vault = Arc::new(MemoryDiscordVault::new());
        vault.set_bot_token(FIXTURE_TOKEN);
        let mut adapter = DiscordAdapter::new(vault);
        let (tx, mut rx) = unbounded_channel();
        adapter.start(tx.clone());
        let events = drain(&mut rx);
        assert!(events.iter().any(|event| matches!(
            event,
            AdapterEvent::Status { detail, status, .. }
                if *status == AdapterStatus::Stubbed && detail.contains("not ready")
        )));
        assert!(conversations(&events).is_empty());
        assert!(messages(&events).is_empty());
        for command in [
            AdapterCommand::LoadChats {
                protocol: ProtocolId::Discord,
            },
            AdapterCommand::OpenChat {
                protocol: ProtocolId::Discord,
                conversation_id: conversation_id(GUILD, GENERAL),
            },
        ] {
            assert!(matches!(
                adapter.handle(command, &tx),
                Err(AdapterError::Unavailable { .. })
            ));
        }
    }

    #[tokio::test]
    async fn missing_token_is_stubbed_and_not_linked() {
        let (mut adapter, _vault) = fake_adapter(Arc::new(FakeDiscordApi::guild_fixture()), None);
        let (tx, mut rx) = unbounded_channel();
        adapter.start(tx.clone());
        let events = drain(&mut rx);
        assert!(conversations(&events).is_empty());
        let Some(AdapterEvent::Status { status, detail, .. }) = events.first() else {
            panic!("missing-token status");
        };
        assert_eq!(*status, AdapterStatus::Stubbed);
        assert!(detail.contains(BOT_TOKEN_MISSING));
        assert!(!DiscordAdapter::inbox_account_linked(*status, detail));
        assert!(matches!(
            adapter.handle(
                AdapterCommand::LoadChats {
                    protocol: ProtocolId::Discord
                },
                &tx
            ),
            Err(AdapterError::Unavailable { .. })
        ));
    }

    /// A stored bot token must not appear in events or `Debug`, and it must
    /// not mark the account ready before the guild list returns.
    #[tokio::test]
    async fn stored_bot_token_is_not_logged_and_does_not_mark_ready() {
        let api = Arc::new(FakeDiscordApi::guild_fixture());
        let hold = Arc::new(Notify::new());
        let arrived = Arc::new(Notify::new());
        let reached = arrived.notified();
        tokio::pin!(reached);
        api.state().hold_channels = Some(Arc::clone(&hold));
        api.state().channels_at_barrier = Some(Arc::clone(&arrived));
        let (mut adapter, _vault) = fake_adapter(Arc::clone(&api), Some(FIXTURE_TOKEN));
        let (tx, mut rx) = unbounded_channel();
        adapter.start(tx);
        tokio::time::timeout(Duration::from_secs(2), reached)
            .await
            .expect("channel request reached the barrier");
        let events = drain(&mut rx);
        let rendered = format!("{events:?} {adapter:?}");
        assert!(
            !rendered.contains(FIXTURE_TOKEN),
            "the bot token must not be logged"
        );
        assert!(
            events.iter().all(|event| !is_ready(event)),
            "a stored token is not Ready before the guild list returns"
        );
        assert!(events.iter().all(|event| {
            !matches!(
                event,
                AdapterEvent::Account {
                    state: AccountState::Linked,
                    ..
                }
            )
        }));
        hold.notify_one();
    }

    #[tokio::test]
    async fn channel_list_shows_only_readable_guild_text_channels() {
        let (_adapter, _tx, _rx, events) =
            connected(Arc::new(FakeDiscordApi::guild_fixture())).await;
        let rendered = format!("{events:?}");
        assert!(!rendered.contains(FIXTURE_TOKEN));

        let rows = conversations(&events);
        let ids: Vec<&str> = rows.iter().map(|row| row.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                conversation_id(GUILD, GENERAL).as_str(),
                conversation_id(GUILD, NEWS).as_str(),
            ]
        );
        assert!(!rendered.contains(&conversation_id(GUILD, SECRET)));
        assert!(!rendered.contains(&conversation_id(GUILD, VOICE)));
        assert!(!rendered.contains(&LOCKED_GUILD.to_string()));
        let general = rows[0];
        assert_eq!(general.protocol, ProtocolId::Discord);
        assert_eq!(general.title, "#general");
        assert_eq!(general.participant, "Test guild");
        assert_eq!(general.preview, "reply from the bot");
        assert!(general.writable);
        assert!(!rows[1].writable);
        assert!(rows[1].preview.is_empty());

        let ready_at = events
            .iter()
            .position(|event| {
                matches!(
                    event,
                    AdapterEvent::Status {
                        status: AdapterStatus::Ready,
                        detail,
                        ..
                    } if detail.contains("2 guild channels")
                )
            })
            .expect("ready status");
        let first_row = events
            .iter()
            .position(|event| matches!(event, AdapterEvent::ConversationUpsert { .. }))
            .expect("channel row");
        assert!(ready_at < first_row, "ready before the inbox");
        let linked_at = events
            .iter()
            .position(|event| {
                matches!(
                    event,
                    AdapterEvent::Account {
                        state: AccountState::Linked,
                        ..
                    }
                )
            })
            .expect("linked");
        assert!(linked_at < first_row, "linked before the inbox");
        let AdapterEvent::Status { status, detail, .. } = &events[ready_at] else {
            panic!("ready status");
        };
        assert!(
            DiscordAdapter::inbox_account_linked(*status, detail)
                == DiscordAdapter::bot_inbox_compiled()
        );
        assert!(events.iter().any(|event| matches!(
            event,
            AdapterEvent::Status {
                status: AdapterStatus::Connecting,
                ..
            }
        )));
    }

    #[tokio::test]
    async fn a_failed_preview_keeps_the_channel_list() {
        let api = Arc::new(FakeDiscordApi::guild_fixture());
        api.state().history.insert(
            NEWS,
            vec![super::api::MessageSummary {
                id: 9,
                author_id: 42,
                webhook: false,
                author: "ada".into(),
                content: "news line".into(),
                images: 0,
                files: 0,
                embeds: 0,
                stickers: 0,
                audio: None,
                image: None,
                video: None,
                sticker: None,
                reactions: Vec::new(),
                reply_to: None,
                edited: false,
            }],
        );
        // A 500 is `Rejected`, not Forbidden or NotFound.
        api.state()
            .preview_failures
            .insert(GENERAL, super::api::DiscordApiError::Rejected);
        let (mut adapter, tx, mut rx, events) = connected(Arc::clone(&api)).await;
        assert_preview_failure_keeps_channels(&events);
        api.state()
            .preview_failures
            .insert(GENERAL, super::api::DiscordApiError::Rejected);
        adapter
            .handle(
                AdapterCommand::LoadChats {
                    protocol: ProtocolId::Discord,
                },
                &tx,
            )
            .expect("reload");
        let reloaded = until(&mut rx, |event| {
            matches!(
                event,
                AdapterEvent::ConversationUpsert { conversation }
                    if conversation.preview == "news line"
            )
        })
        .await;
        assert_preview_failure_keeps_channels(&reloaded);
    }

    #[tokio::test]
    async fn a_preview_401_unlinks_the_account() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let release = Arc::new(AtomicBool::new(false));
        let mut fake = FakeDiscordApi::guild_fixture();
        fake.hold_preview = Some(Arc::clone(&release));
        let api = Arc::new(fake);
        api.state()
            .preview_failures
            .insert(GENERAL, super::api::DiscordApiError::Unauthorized);
        let (_adapter, _tx, mut rx, events) = connected(Arc::clone(&api)).await;
        assert!(events.iter().any(|event| matches!(
            event,
            AdapterEvent::Account {
                state: AccountState::Linked,
                ..
            }
        )));
        assert!(
            !events.iter().any(|event| matches!(
                event,
                AdapterEvent::Account {
                    state: AccountState::Unlinked,
                    ..
                }
            )),
            "the list links before the preview 401"
        );
        release.store(true, Ordering::SeqCst);
        let late = until(&mut rx, |event| {
            matches!(event, AdapterEvent::Notice { .. })
        })
        .await;
        assert!(late.iter().any(|event| matches!(
            event,
            AdapterEvent::Account {
                state: AccountState::Unlinked,
                ..
            }
        )));
        assert!(late.iter().any(|event| matches!(
            event,
            AdapterEvent::Notice { text, .. } if text.contains("Replace discord.bot_token")
        )));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn linked_before_preview_fetches_and_previews_stay_bounded() {
        use std::sync::atomic::{AtomicBool, Ordering};

        use super::api::{ChannelKind, ChannelSummary};
        use super::inbox::PREVIEW_FETCH_CONCURRENCY;

        let mut fake = FakeDiscordApi::guild_fixture();
        let release = Arc::new(AtomicBool::new(false));
        fake.hold_preview = Some(Arc::clone(&release));
        fake.state().channels.insert(
            GUILD,
            (0..20)
                .map(|n| ChannelSummary {
                    id: 3_000 + n,
                    name: format!("c{n}"),
                    kind: ChannelKind::Text,
                    last_message_id: None,
                    overwrites: Vec::new(),
                })
                .collect(),
        );
        let api = Arc::new(fake);
        let (mut adapter, _vault) = fake_adapter(Arc::clone(&api), Some(FIXTURE_TOKEN));
        let (tx, mut rx) = unbounded_channel();
        adapter
            .handle(
                AdapterCommand::ConnectDiscord {
                    mode: DiscordAuthMode::Bot,
                },
                &tx,
            )
            .expect("connect");
        let mut events = until(&mut rx, |event| {
            matches!(
                event,
                AdapterEvent::Account {
                    state: AccountState::Linked,
                    ..
                }
            )
        })
        .await;
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        assert_eq!(
            api.preview_calls.load(Ordering::SeqCst),
            0,
            "Linked before any preview fetch"
        );
        let rows = conversations(&events);
        assert_eq!(rows.len(), 20, "the list is published before previews");
        assert!(rows.iter().all(|row| row.preview.is_empty()));

        for _ in 0..200 {
            if api.preview_in_flight.load(Ordering::SeqCst) >= PREVIEW_FETCH_CONCURRENCY {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(
            api.preview_calls.load(Ordering::SeqCst),
            PREVIEW_FETCH_CONCURRENCY,
            "20 channels do not all call history before the first batch finishes"
        );
        assert!(api.preview_max_in_flight.load(Ordering::SeqCst) <= PREVIEW_FETCH_CONCURRENCY);

        release.store(true, Ordering::SeqCst);
        for _ in 0..2_000 {
            if api.preview_calls.load(Ordering::SeqCst) == 20
                && api.preview_in_flight.load(Ordering::SeqCst) == 0
            {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(api.preview_calls.load(Ordering::SeqCst), 20);
        assert!(api.preview_max_in_flight.load(Ordering::SeqCst) <= PREVIEW_FETCH_CONCURRENCY);
    }

    #[tokio::test]
    async fn a_rate_limited_preview_is_retried() {
        let api = Arc::new(FakeDiscordApi::guild_fixture());
        api.state().preview_failures.insert(
            GENERAL,
            super::api::DiscordApiError::RateLimited {
                retry_after: Duration::from_millis(1),
            },
        );
        let (_adapter, _tx, _rx, events) = connected(Arc::clone(&api)).await;
        let general = conversations(&events)
            .into_iter()
            .find(|row| row.title == "#general")
            .expect("general");
        assert_eq!(general.preview, "reply from the bot");
        assert!(
            api.preview_calls.load(std::sync::atomic::Ordering::SeqCst) >= 2,
            "a 429 is tried again"
        );
    }

    fn assert_preview_failure_keeps_channels(events: &[AdapterEvent]) {
        let rows = conversations(events);
        assert_eq!(rows.len(), 2, "one preview failure does not drop the list");
        let general = rows
            .iter()
            .find(|row| row.title == "#general")
            .expect("general");
        let news = rows.iter().find(|row| row.title == "#news").expect("news");
        assert!(general.preview.is_empty());
        assert!(!general.preview.contains("Guild channel"));
        assert_eq!(news.preview, "news line");
        assert!(events.iter().any(|event| matches!(
            event,
            AdapterEvent::Account {
                state: AccountState::Linked,
                ..
            }
        )));
        assert!(!events.iter().any(|event| matches!(
            event,
            AdapterEvent::CommandFailed { .. }
                | AdapterEvent::Status {
                    status: AdapterStatus::Error,
                    ..
                }
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            AdapterEvent::Status {
                status: AdapterStatus::Ready,
                detail,
                ..
            } if detail.contains("2 guild channels")
        )));
    }

    #[tokio::test]
    async fn open_chat_loads_history_oldest_first() {
        let (mut adapter, tx, mut rx, _) =
            connected(Arc::new(FakeDiscordApi::guild_fixture())).await;
        let id = conversation_id(GUILD, GENERAL);
        adapter
            .handle(
                AdapterCommand::OpenChat {
                    protocol: ProtocolId::Discord,
                    conversation_id: id.clone(),
                },
                &tx,
            )
            .expect("open");
        let events = until(&mut rx, |event| {
            matches!(
                event,
                AdapterEvent::HistoryLoaded { conversation_id, .. } if conversation_id == &id
            )
        })
        .await;
        let rows = messages(&events);
        let bodies: Vec<&str> = rows.iter().map(|row| row.body.as_str()).collect();
        assert_eq!(
            bodies,
            vec!["hello guild", "[no text]", "reply from the bot"]
        );
        assert!(rows.iter().all(|row| row.conversation_id == id));
        let alice = events.iter().find_map(|event| match event {
            AdapterEvent::User { user, .. } => Some(user),
            _ => None,
        });
        let alice = alice.expect("the author comes before the row");
        assert_eq!(alice.name, "alice");
        assert_eq!(rows[0].sender_id.as_ref(), Some(&alice.id));
        assert!(!rows[0].outbound);
        assert!(rows[2].outbound, "bot {BOT_ID} messages are outbound");
    }

    /// A voice message in the history has a player. Play downloads it from
    /// the CDN into the voice folder. A handle with no history row fails.
    #[tokio::test]
    async fn a_voice_message_downloads_for_the_player() {
        const URL: &str = "https://cdn.discordapp.com/attachments/1/2/voice-message.ogg";
        let fake = FakeDiscordApi::guild_fixture();
        {
            let mut state = fake.state();
            let history = state.history.get_mut(&GENERAL).expect("general");
            let row = history
                .iter_mut()
                .find(|message| message.id == 2)
                .expect("the empty message");
            row.files = 1;
            row.audio = Some(super::api::AudioSummary {
                url: URL.into(),
                duration_secs: 3,
                voice: true,
            });
            state.downloads.insert(URL.into(), b"OggS-voice".to_vec());
        }
        let (mut adapter, tx, mut rx, _) = connected(Arc::new(fake)).await;
        let id = conversation_id(GUILD, GENERAL);
        adapter
            .handle(
                AdapterCommand::OpenChat {
                    protocol: ProtocolId::Discord,
                    conversation_id: id.clone(),
                },
                &tx,
            )
            .expect("open");
        let events = until(&mut rx, |event| {
            matches!(
                event,
                AdapterEvent::HistoryLoaded { conversation_id, .. } if conversation_id == &id
            )
        })
        .await;
        let rows = messages(&events);
        let voice = rows
            .iter()
            .find(|row| row.body == "[voice message]")
            .expect("the voice row");
        let audio = voice.audio.as_ref().expect("a player");
        assert_eq!(audio.duration_secs(), 3);
        assert_eq!(audio.file_id(), super::inbox::voice_file_id(2));
        let file_id = audio.file_id();
        adapter
            .handle(
                AdapterCommand::DownloadVoice {
                    protocol: ProtocolId::Discord,
                    file_id,
                },
                &tx,
            )
            .expect("download");
        let events = until(&mut rx, |event| {
            matches!(
                event,
                AdapterEvent::VoiceReady { .. } | AdapterEvent::VoiceFailed { .. }
            )
        })
        .await;
        let path = events
            .iter()
            .find_map(|event| match event {
                AdapterEvent::VoiceReady { path, .. } => Some(path.clone()),
                _ => None,
            })
            .expect("ready");
        assert_eq!(std::fs::read(path.as_path()).expect("file"), b"OggS-voice");
        let _ = std::fs::remove_file(path.as_path());
        adapter
            .handle(
                AdapterCommand::DownloadVoice {
                    protocol: ProtocolId::Discord,
                    file_id: file_id.wrapping_add(1).max(1),
                },
                &tx,
            )
            .expect("download");
        let events = until(&mut rx, |event| {
            matches!(
                event,
                AdapterEvent::VoiceReady { .. } | AdapterEvent::VoiceFailed { .. }
            )
        })
        .await;
        assert!(
            events
                .iter()
                .any(|event| matches!(event, AdapterEvent::VoiceFailed { .. }))
        );
    }

    /// A history row with an image shows "[image]" first. Its row then
    /// comes again with the photo, and the label goes. A reopen shows the
    /// photo at once and does not download it again.
    #[tokio::test]
    async fn an_image_row_comes_again_with_its_photo() {
        const URL: &str = "https://cdn.discordapp.com/attachments/1/2/lake.png";
        let mut png = std::io::Cursor::new(Vec::new());
        image::RgbImage::from_pixel(6, 3, image::Rgb([10, 20, 30]))
            .write_to(&mut png, image::ImageFormat::Png)
            .expect("png");
        let fake = FakeDiscordApi::guild_fixture();
        {
            let mut state = fake.state();
            let history = state.history.get_mut(&GENERAL).expect("general");
            let row = history
                .iter_mut()
                .find(|message| message.id == 2)
                .expect("the empty message");
            row.images = 1;
            row.image = Some(super::api::ImageSummary { url: URL.into() });
            state.downloads.insert(URL.into(), png.into_inner());
        }
        let (mut adapter, tx, mut rx, _) = connected(Arc::new(fake)).await;
        let id = conversation_id(GUILD, GENERAL);
        let open = |adapter: &mut DiscordAdapter| {
            adapter
                .handle(
                    AdapterCommand::OpenChat {
                        protocol: ProtocolId::Discord,
                        conversation_id: id.clone(),
                    },
                    &tx,
                )
                .expect("open");
        };
        open(&mut adapter);
        let events = until(&mut rx, |event| {
            matches!(
                event,
                AdapterEvent::MessageReceived { message } if message.photo.is_some()
            )
        })
        .await;
        let rows = messages(&events);
        let first = rows
            .iter()
            .find(|row| row.id.ends_with(":2") && row.photo.is_none())
            .expect("the row before its photo");
        assert_eq!(first.body, "[image]");
        let shown = rows
            .iter()
            .find(|row| row.photo.is_some())
            .expect("the row with its photo");
        assert_eq!(shown.body, "");
        let photo = shown.photo.as_ref().expect("photo");
        assert_eq!((photo.width, photo.height), (6, 3));

        open(&mut adapter);
        let events = until(&mut rx, |event| {
            matches!(
                event,
                AdapterEvent::HistoryLoaded { conversation_id, .. } if conversation_id == &id
            )
        })
        .await;
        let again = messages(&events);
        let row = again
            .iter()
            .find(|row| row.id.ends_with(":2"))
            .expect("the row");
        assert!(row.photo.is_some(), "the cache shows it at once");
    }

    /// A video attachment in the history has a clip. Play downloads it from
    /// the CDN into the folder of the player files. A clip that does not
    /// download, and a handle with no history row, fail.
    #[tokio::test]
    async fn a_video_attachment_downloads_for_the_player() {
        const URL: &str = "https://cdn.discordapp.com/attachments/1/2/lake.mp4";
        const GONE: &str = "https://cdn.discordapp.com/attachments/1/3/gone.mp4";
        let fake = FakeDiscordApi::guild_fixture();
        {
            let mut state = fake.state();
            let history = state.history.get_mut(&GENERAL).expect("general");
            let video = |url: &str| super::api::VideoSummary {
                url: url.into(),
                duration_secs: 0,
                width: 640,
                height: 360,
                gif: false,
            };
            let row = history
                .iter_mut()
                .find(|message| message.id == 2)
                .expect("the empty message");
            row.files = 1;
            row.video = Some(video(URL));
            let mut gone = super::fake_api::message(9, 42, "ada", "the lake");
            gone.files = 1;
            gone.video = Some(video(GONE));
            history.insert(0, gone);
            state.downloads.insert(URL.into(), b"ftyp-clip".to_vec());
        }
        let (mut adapter, tx, mut rx, _) = connected(Arc::new(fake)).await;
        let id = conversation_id(GUILD, GENERAL);
        adapter
            .handle(
                AdapterCommand::OpenChat {
                    protocol: ProtocolId::Discord,
                    conversation_id: id.clone(),
                },
                &tx,
            )
            .expect("open");
        let events = until(&mut rx, |event| {
            matches!(
                event,
                AdapterEvent::HistoryLoaded { conversation_id, .. } if conversation_id == &id
            )
        })
        .await;
        let rows = messages(&events);
        let row = rows
            .iter()
            .find(|row| row.id.ends_with(":2"))
            .expect("the video row");
        assert_eq!(row.body, "[video]");
        assert!(row.photo.is_none(), "Discord gives no thumbnail");
        let clip = row.video.as_ref().expect("a clip");
        assert_eq!(clip.file_id(), super::inbox::video_file_id(2));
        assert_eq!(clip.size(), (640, 360));
        let captioned = rows
            .iter()
            .find(|row| row.id.ends_with(":9"))
            .expect("the row with a caption");
        assert_eq!(captioned.body, "the lake");
        let gone_id = captioned.video.as_ref().expect("a clip").file_id();
        let play = |adapter: &mut DiscordAdapter, file_id: i32| {
            adapter
                .handle(
                    AdapterCommand::DownloadVideo {
                        protocol: ProtocolId::Discord,
                        file_id,
                    },
                    &tx,
                )
                .expect("download");
        };
        let answer = |event: &AdapterEvent| {
            matches!(
                event,
                AdapterEvent::VideoReady { .. } | AdapterEvent::VideoFailed { .. }
            )
        };
        let file_id = clip.file_id();
        play(&mut adapter, file_id);
        let events = until(&mut rx, answer).await;
        let path = events
            .iter()
            .find_map(|event| match event {
                AdapterEvent::VideoReady {
                    path,
                    file_id: ready,
                    ..
                } if *ready == file_id => Some(path.clone()),
                _ => None,
            })
            .expect("ready");
        assert!(path.as_path().is_absolute());
        assert_eq!(std::fs::read(path.as_path()).expect("file"), b"ftyp-clip");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let file = std::fs::metadata(path.as_path()).expect("file");
            assert_eq!(file.permissions().mode() & 0o777, 0o600);
        }
        let _ = std::fs::remove_file(path.as_path());
        // The CDN does not have this clip.
        play(&mut adapter, gone_id);
        let events = until(&mut rx, answer).await;
        assert!(events.iter().any(|event| matches!(
            event,
            AdapterEvent::VideoFailed { file_id, .. } if *file_id == gone_id
        )));
        // No history row has this handle. The audio handle of the row is
        // not a video handle.
        let voice_id = super::inbox::voice_file_id(2);
        play(&mut adapter, voice_id);
        let events = until(&mut rx, answer).await;
        assert!(events.iter().any(|event| matches!(
            event,
            AdapterEvent::VideoFailed { file_id, .. } if *file_id == voice_id
        )));
    }

    /// A row with only a PNG sticker shows "[sticker]" first. Its row then
    /// comes again with the sticker image, and the label goes. A Lottie
    /// sticker keeps its label: the app does not draw it.
    #[tokio::test]
    async fn a_png_sticker_shows_as_an_image_and_a_lottie_sticker_keeps_its_label() {
        use super::api::{StickerFormat, StickerSummary};

        let mut png = std::io::Cursor::new(Vec::new());
        image::RgbaImage::from_pixel(8, 8, image::Rgba([10, 20, 30, 0]))
            .write_to(&mut png, image::ImageFormat::Png)
            .expect("png");
        let fake = FakeDiscordApi::guild_fixture();
        {
            let mut state = fake.state();
            let history = state.history.get_mut(&GENERAL).expect("general");
            let row = history
                .iter_mut()
                .find(|message| message.id == 2)
                .expect("the empty message");
            row.stickers = 1;
            let sticker = StickerSummary {
                id: 77,
                format: StickerFormat::Png,
            };
            row.sticker = Some(sticker);
            let mut lottie = super::fake_api::message(9, 42, "ada", "");
            lottie.stickers = 1;
            lottie.sticker = Some(StickerSummary {
                id: 78,
                format: StickerFormat::Lottie,
            });
            history.insert(0, lottie);
            state
                .downloads
                .insert(sticker.image_url().expect("png"), png.into_inner());
        }
        let (mut adapter, tx, mut rx, _) = connected(Arc::new(fake)).await;
        let id = conversation_id(GUILD, GENERAL);
        adapter
            .handle(
                AdapterCommand::OpenChat {
                    protocol: ProtocolId::Discord,
                    conversation_id: id.clone(),
                },
                &tx,
            )
            .expect("open");
        let events = until(&mut rx, |event| {
            matches!(
                event,
                AdapterEvent::MessageReceived { message } if message.photo.is_some()
            )
        })
        .await;
        let rows = messages(&events);
        let first = rows
            .iter()
            .find(|row| row.id.ends_with(":2") && row.photo.is_none())
            .expect("the row before its image");
        assert_eq!(first.body, "[sticker]");
        let shown = rows
            .iter()
            .find(|row| row.photo.is_some())
            .expect("the row with its image");
        assert!(shown.id.ends_with(":2"));
        assert_eq!(shown.body, "");
        let photo = shown.photo.as_ref().expect("photo");
        assert_eq!((photo.width, photo.height), (8, 8));
        let lottie = rows
            .iter()
            .find(|row| row.id.ends_with(":9"))
            .expect("the lottie row");
        assert_eq!(lottie.body, "[sticker]");
        assert!(lottie.photo.is_none());
    }

    /// The top of the thread asks for the page older than its oldest row.
    /// The rows come, and a short page says that no more come.
    #[tokio::test]
    async fn an_older_page_loads_above_the_oldest_row() {
        let (mut adapter, tx, mut rx, _) =
            connected(Arc::new(FakeDiscordApi::guild_fixture())).await;
        let id = conversation_id(GUILD, GENERAL);
        adapter
            .handle(
                AdapterCommand::LoadOlderMessages {
                    protocol: ProtocolId::Discord,
                    conversation_id: id.clone(),
                    before_message_id: "discord:2".into(),
                    store_cursor: None,
                },
                &tx,
            )
            .expect("older");
        let events = until(&mut rx, |event| {
            matches!(event, AdapterEvent::OlderHistoryLoaded { .. })
        })
        .await;
        let rows = messages(&events);
        let ids: Vec<&str> = rows.iter().map(|row| row.id.as_str()).collect();
        assert_eq!(ids, vec!["discord:1"]);
        assert!(events.iter().any(|event| matches!(
            event,
            AdapterEvent::OlderHistoryLoaded { conversation_id, before_message_id, more: false, .. }
                if conversation_id == &id && before_message_id == "discord:2"
        )));
        // A row id that is not a Discord message ends the load at once.
        adapter
            .handle(
                AdapterCommand::LoadOlderMessages {
                    protocol: ProtocolId::Discord,
                    conversation_id: id.clone(),
                    before_message_id: "telegram:1:2".into(),
                    store_cursor: None,
                },
                &tx,
            )
            .expect("older");
        let events = until(&mut rx, |event| {
            matches!(event, AdapterEvent::OlderHistoryLoaded { .. })
        })
        .await;
        assert!(messages(&events).is_empty());
    }

    #[tokio::test]
    async fn reopen_drops_rows_missing_from_the_new_history_page() {
        let hold = Arc::new(Notify::new());
        let mut fake = FakeDiscordApi::guild_fixture();
        fake.hold_send = Some(Arc::clone(&hold));
        let api = Arc::new(fake);
        let (mut adapter, tx, mut rx, _) = connected(Arc::clone(&api)).await;
        let id = conversation_id(GUILD, GENERAL);
        adapter
            .handle(
                AdapterCommand::OpenChat {
                    protocol: ProtocolId::Discord,
                    conversation_id: id.clone(),
                },
                &tx,
            )
            .expect("open");
        let _ = until(&mut rx, |event| {
            matches!(event, AdapterEvent::HistoryLoaded { .. })
        })
        .await;
        api.state()
            .history
            .get_mut(&GENERAL)
            .expect("history")
            .retain(|message| message.id != 1);
        adapter
            .handle(
                AdapterCommand::SendText {
                    protocol: ProtocolId::Discord,
                    conversation_id: id.clone(),
                    body: "still sending".into(),
                    request: 3,
                    reply_to: None,
                },
                &tx,
            )
            .expect("pending");
        adapter
            .handle(
                AdapterCommand::OpenChat {
                    protocol: ProtocolId::Discord,
                    conversation_id: id.clone(),
                },
                &tx,
            )
            .expect("reopen");
        let events = until(&mut rx, |event| {
            matches!(event, AdapterEvent::HistoryLoaded { .. })
        })
        .await;
        let removed: Vec<&str> = events
            .iter()
            .filter_map(|event| match event {
                AdapterEvent::MessagesRemoved { message_ids, .. } => {
                    Some(message_ids.iter().map(String::as_str))
                }
                _ => None,
            })
            .flatten()
            .collect();
        assert_eq!(removed, vec!["discord:1"]);
        hold.notify_waiters();
    }

    #[tokio::test]
    async fn history_failure_is_a_channel_note_and_not_ready() {
        let api = Arc::new(FakeDiscordApi::guild_fixture());
        let (mut adapter, tx, mut rx, _) = connected(Arc::clone(&api)).await;
        api.state().next_error = Some(api::DiscordApiError::Transport);
        let id = conversation_id(GUILD, GENERAL);
        adapter
            .handle(
                AdapterCommand::OpenChat {
                    protocol: ProtocolId::Discord,
                    conversation_id: id.clone(),
                },
                &tx,
            )
            .expect("open");
        let events = until(&mut rx, |event| {
            matches!(event, AdapterEvent::HistoryLoaded { .. })
        })
        .await;
        assert!(events.iter().any(|event| matches!(
            event,
            AdapterEvent::CommandFailed { detail, conversation_id, .. }
                if conversation_id.as_deref() == Some(id.as_str())
                    && detail.contains("network error")
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            AdapterEvent::HistoryLoaded { conversation_id, .. } if conversation_id == &id
        )));
        assert!(!events.iter().any(|event| matches!(
            event,
            AdapterEvent::Status {
                status: AdapterStatus::Ready,
                ..
            }
        )));
        assert!(messages(&events).is_empty());
    }

    #[tokio::test]
    async fn a_revoked_token_on_history_unlinks_the_account() {
        let api = Arc::new(FakeDiscordApi::guild_fixture());
        let (mut adapter, tx, mut rx, _) = connected(Arc::clone(&api)).await;
        api.state().unauthorized = true;
        let id = conversation_id(GUILD, GENERAL);
        adapter
            .handle(
                AdapterCommand::OpenChat {
                    protocol: ProtocolId::Discord,
                    conversation_id: id.clone(),
                },
                &tx,
            )
            .expect("open");
        let events = until(&mut rx, |event| {
            matches!(event, AdapterEvent::Notice { .. })
        })
        .await;
        let failed = events
            .iter()
            .position(|event| matches!(event, AdapterEvent::CommandFailed { .. }))
            .expect("command failed");
        let loaded = events
            .iter()
            .position(|event| {
                matches!(event, AdapterEvent::HistoryLoaded { conversation_id, .. } if conversation_id == &id)
            })
            .expect("history loaded");
        let unlinked = events
            .iter()
            .position(|event| {
                matches!(
                    event,
                    AdapterEvent::Account {
                        state: AccountState::Unlinked,
                        ..
                    }
                )
            })
            .expect("unlinked");
        assert!(failed < loaded && loaded < unlinked);
        assert!(events.iter().any(|event| matches!(
            event,
            AdapterEvent::Notice { text, .. } if text.contains("Replace discord.bot_token")
        )));
    }

    #[tokio::test]
    async fn a_revoked_token_settles_a_pending_send_and_load_before_unlink() {
        let hold = Arc::new(Notify::new());
        let mut fake = FakeDiscordApi::guild_fixture();
        fake.hold_send = Some(Arc::clone(&hold));
        let api = Arc::new(fake);
        let (mut adapter, tx, mut rx, _) = connected(Arc::clone(&api)).await;
        let id = conversation_id(GUILD, GENERAL);
        adapter
            .handle(
                AdapterCommand::SendText {
                    protocol: ProtocolId::Discord,
                    conversation_id: id.clone(),
                    body: "keep me".into(),
                    request: 7,
                    reply_to: None,
                },
                &tx,
            )
            .expect("send");
        let _ = until(&mut rx, |event| {
            matches!(event, AdapterEvent::MessageReceived { .. })
        })
        .await;
        api.state().unauthorized = true;
        adapter
            .handle(
                AdapterCommand::OpenChat {
                    protocol: ProtocolId::Discord,
                    conversation_id: id.clone(),
                },
                &tx,
            )
            .expect("open");
        let events = until(&mut rx, |event| {
            matches!(event, AdapterEvent::Notice { .. })
        })
        .await;
        let rejected = events
            .iter()
            .position(|event| matches!(event, AdapterEvent::SendRejected { request: 7, .. }))
            .expect("send rejected");
        let failed = events
            .iter()
            .position(|event| {
                matches!(
                    event,
                    AdapterEvent::CommandFailed { conversation_id, .. }
                        if conversation_id.as_deref() == Some(id.as_str())
                )
            })
            .expect("load failed");
        let loaded = events
            .iter()
            .position(|event| {
                matches!(
                    event,
                    AdapterEvent::HistoryLoaded { conversation_id, .. } if conversation_id == &id
                )
            })
            .expect("history loaded");
        let unlinked = events
            .iter()
            .position(|event| {
                matches!(
                    event,
                    AdapterEvent::Account {
                        state: AccountState::Unlinked,
                        ..
                    }
                )
            })
            .expect("unlinked");
        assert!(
            rejected < unlinked && failed < unlinked && loaded < unlinked,
            "settle the send and the load before Unlinked"
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, AdapterEvent::SendRejected { request: 7, .. }))
                .count(),
            1
        );
        hold.notify_waiters();
        tokio::time::sleep(Duration::from_millis(50)).await;
        let rest = drain(&mut rx);
        assert!(
            !rest.iter().any(|event| {
                matches!(
                    event,
                    AdapterEvent::SendRejected { .. }
                        | AdapterEvent::HistoryLoaded { .. }
                        | AdapterEvent::CommandFailed { .. }
                        | AdapterEvent::MessageReceived { .. }
                        | AdapterEvent::MessageReplaced { .. }
                        | AdapterEvent::MessagesRemoved { .. }
                )
            }),
            "the old session publishes nothing after Unlinked"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_send_completing_beside_a_401_settle_emits_one_result() {
        use super::api::SendResultPause;

        let pause = Arc::new(SendResultPause::default());
        let mut fake = FakeDiscordApi::guild_fixture();
        fake.send_result_pause = Some(Arc::clone(&pause));
        let api = Arc::new(fake);
        let (mut adapter, tx, mut rx, _) = connected(Arc::clone(&api)).await;
        let id = conversation_id(GUILD, GENERAL);
        adapter
            .handle(
                AdapterCommand::SendText {
                    protocol: ProtocolId::Discord,
                    conversation_id: id.clone(),
                    body: "keep me".into(),
                    request: 7,
                    reply_to: None,
                },
                &tx,
            )
            .expect("send");
        // The send has queued its result and is waiting. The 401 runs now.
        pause.arrived.notified().await;
        api.state().unauthorized = true;
        adapter
            .handle(
                AdapterCommand::OpenChat {
                    protocol: ProtocolId::Discord,
                    conversation_id: id,
                },
                &tx,
            )
            .expect("open");
        let events = until(&mut rx, |event| {
            matches!(event, AdapterEvent::Notice { .. })
        })
        .await;
        let results: Vec<_> = events
            .iter()
            .enumerate()
            .filter(|(_, event)| {
                matches!(
                    event,
                    AdapterEvent::SendAccepted { request: 7, .. }
                        | AdapterEvent::SendRejected { request: 7, .. }
                )
            })
            .collect();
        assert_eq!(results.len(), 1, "exactly one result event for the send");
        let unlinked = events
            .iter()
            .position(|event| {
                matches!(
                    event,
                    AdapterEvent::Account {
                        state: AccountState::Unlinked,
                        ..
                    }
                )
            })
            .expect("unlinked");
        assert!(
            results[0].0 < unlinked,
            "the result is queued before Unlinked"
        );
        assert!(matches!(
            results[0].1,
            AdapterEvent::SendAccepted { request: 7, .. }
        ));
        pause.release.notify_one();
        tokio::time::sleep(Duration::from_millis(50)).await;
        let rest = drain(&mut rx);
        assert!(
            !rest.iter().any(|event| {
                matches!(
                    event,
                    AdapterEvent::SendAccepted { request: 7, .. }
                        | AdapterEvent::SendRejected { request: 7, .. }
                )
            }),
            "the send task does not queue a second result after the 401"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn many_sends_beside_a_401_each_get_one_result() {
        use std::sync::atomic::Ordering;

        const IN_FLIGHT: u64 = 16;
        const RACING: u64 = 8;
        const AFTER: u64 = 8;

        let hold = Arc::new(Notify::new());
        let mut fake = FakeDiscordApi::guild_fixture();
        fake.hold_send = Some(Arc::clone(&hold));
        let api = Arc::new(fake);
        let (mut adapter, tx, mut rx, _) = connected(Arc::clone(&api)).await;
        let id = conversation_id(GUILD, GENERAL);
        for request in 0..IN_FLIGHT {
            adapter
                .handle(
                    AdapterCommand::SendText {
                        protocol: ProtocolId::Discord,
                        conversation_id: id.clone(),
                        body: format!("m{request}"),
                        request,
                        reply_to: None,
                    },
                    &tx,
                )
                .expect("send");
        }
        for _ in 0..50 {
            if api.sends_at_hold.load(Ordering::SeqCst) == usize::try_from(IN_FLIGHT).unwrap_or(0) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            api.sends_at_hold.load(Ordering::SeqCst),
            usize::try_from(IN_FLIGHT).unwrap_or(0),
            "the in-flight sends are waiting"
        );
        api.state().unauthorized = true;
        adapter
            .handle(
                AdapterCommand::OpenChat {
                    protocol: ProtocolId::Discord,
                    conversation_id: id.clone(),
                },
                &tx,
            )
            .expect("open");
        for request in IN_FLIGHT..IN_FLIGHT + RACING {
            adapter
                .handle(
                    AdapterCommand::SendText {
                        protocol: ProtocolId::Discord,
                        conversation_id: id.clone(),
                        body: format!("m{request}"),
                        request,
                        reply_to: None,
                    },
                    &tx,
                )
                .expect("racing send");
        }
        let mut events = until(&mut rx, |event| {
            matches!(event, AdapterEvent::Notice { .. })
        })
        .await;
        hold.notify_waiters();
        tokio::time::sleep(Duration::from_millis(50)).await;
        events.extend(drain(&mut rx));
        for request in IN_FLIGHT + RACING..IN_FLIGHT + RACING + AFTER {
            adapter
                .handle(
                    AdapterCommand::SendText {
                        protocol: ProtocolId::Discord,
                        conversation_id: id.clone(),
                        body: format!("m{request}"),
                        request,
                        reply_to: None,
                    },
                    &tx,
                )
                .expect("send after unlink");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        events.extend(drain(&mut rx));

        let unlinked = events
            .iter()
            .position(|event| {
                matches!(
                    event,
                    AdapterEvent::Account {
                        state: AccountState::Unlinked,
                        ..
                    }
                )
            })
            .expect("unlinked");
        let mut counts = std::collections::HashMap::<u64, usize>::new();
        for (index, event) in events.iter().enumerate() {
            let request = match event {
                AdapterEvent::SendAccepted { request, .. } => {
                    assert!(index < unlinked, "send {request} accepted after Unlinked");
                    *request
                }
                AdapterEvent::SendRejected { request, .. } => *request,
                _ => continue,
            };
            *counts.entry(request).or_default() += 1;
        }
        let total = IN_FLIGHT + RACING + AFTER;
        for request in 0..total {
            assert_eq!(
                counts.get(&request).copied().unwrap_or(0),
                1,
                "send {request} has one result"
            );
        }
    }

    #[tokio::test]
    async fn a_revoked_send_drops_the_session() {
        let api = Arc::new(FakeDiscordApi::guild_fixture());
        let (mut adapter, tx, mut rx, _) = connected(Arc::clone(&api)).await;
        api.state().unauthorized = true;
        let id = conversation_id(GUILD, GENERAL);
        adapter
            .handle(
                AdapterCommand::SendText {
                    protocol: ProtocolId::Discord,
                    conversation_id: id.clone(),
                    body: "too late".into(),
                    request: 1,
                    reply_to: None,
                },
                &tx,
            )
            .expect("send");
        let _ = until(&mut rx, |event| {
            matches!(event, AdapterEvent::Notice { .. })
        })
        .await;
        let err = adapter.handle(
            AdapterCommand::OpenChat {
                protocol: ProtocolId::Discord,
                conversation_id: id,
            },
            &tx,
        );
        assert!(matches!(
            err,
            Err(AdapterError::Unavailable { reason, .. }) if reason == NOT_CONNECTED_REASON
        ));
    }

    #[tokio::test]
    async fn send_text_shows_pending_then_the_sent_message() {
        let api = Arc::new(FakeDiscordApi::guild_fixture());
        let (mut adapter, tx, mut rx, _) = connected(Arc::clone(&api)).await;
        let id = conversation_id(GUILD, GENERAL);
        adapter
            .handle(
                AdapterCommand::SendText {
                    protocol: ProtocolId::Discord,
                    conversation_id: id.clone(),
                    body: "hi from thinwire".into(),
                    request: 0,
                    reply_to: None,
                },
                &tx,
            )
            .expect("send");
        let events = until(&mut rx, |event| {
            matches!(event, AdapterEvent::MessageReplaced { .. })
        })
        .await;
        assert!(events.iter().any(|event| matches!(
            event,
            AdapterEvent::SendAccepted { request: 0, conversation_id, .. }
                if conversation_id == &id
        )));
        let pending = messages(&events);
        assert_eq!(pending.len(), 1);
        assert!(pending[0].outbound);
        assert!(pending[0].id.starts_with("discord:pending:"));
        let Some(AdapterEvent::MessageReplaced {
            protocol,
            conversation_id,
            old_id,
            message,
        }) = events.last()
        else {
            panic!("replace event");
        };
        assert_eq!(*protocol, ProtocolId::Discord);
        assert_eq!(conversation_id, &id);
        assert_eq!(old_id, &pending[0].id);
        assert_eq!(message.body, "hi from thinwire");
        assert!(message.outbound);
        assert_eq!(
            api.state().sent,
            vec![(GENERAL, "hi from thinwire".to_string())]
        );
    }

    /// A reply names its message. A reaction reads the counts of the
    /// message again. A delete removes the row.
    #[tokio::test]
    async fn reply_react_and_delete_go_to_discord() {
        let api = Arc::new(FakeDiscordApi::guild_fixture());
        api.state()
            .history
            .entry(GENERAL)
            .or_default()
            .push(super::fake_api::message(777, 1, "Ada", "hello"));
        let (mut adapter, tx, mut rx, _) = connected(Arc::clone(&api)).await;
        let id = conversation_id(GUILD, GENERAL);
        adapter
            .handle(
                AdapterCommand::SendText {
                    protocol: ProtocolId::Discord,
                    conversation_id: id.clone(),
                    body: "yes".into(),
                    request: 0,
                    reply_to: Some("discord:777".into()),
                },
                &tx,
            )
            .expect("send");
        let events = until(&mut rx, |event| {
            matches!(event, AdapterEvent::MessageReplaced { .. })
        })
        .await;
        assert_eq!(api.state().sent_replies, vec![Some(777)]);
        assert_eq!(
            messages(&events)[0].reply_to.as_deref(),
            Some("discord:777"),
            "the pending row shows the reply"
        );

        adapter
            .handle(
                AdapterCommand::React {
                    protocol: ProtocolId::Discord,
                    conversation_id: id.clone(),
                    message_id: "discord:777".into(),
                    emoji: "👍".into(),
                    add: true,
                },
                &tx,
            )
            .expect("react");
        let events = until(&mut rx, |event| {
            matches!(event, AdapterEvent::MessageReactions { .. })
        })
        .await;
        let Some(AdapterEvent::MessageReactions {
            message_id,
            reactions,
            ..
        }) = events.last()
        else {
            panic!("reactions event");
        };
        assert_eq!(message_id, "discord:777");
        assert_eq!(
            reactions,
            &vec![crate::Reaction {
                emoji: "👍".into(),
                count: 1,
                mine: true,
                names: Vec::new(),
            }]
        );

        adapter
            .handle(
                AdapterCommand::DeleteMessage {
                    protocol: ProtocolId::Discord,
                    conversation_id: id.clone(),
                    message_id: "discord:777".into(),
                    for_everyone: true,
                },
                &tx,
            )
            .expect("delete");
        let events = until(&mut rx, |event| {
            matches!(event, AdapterEvent::MessagesRemoved { .. })
        })
        .await;
        assert!(matches!(
            events.last(),
            Some(AdapterEvent::MessagesRemoved { message_ids, .. })
                if message_ids == &vec!["discord:777".to_string()]
        ));
        assert_eq!(api.state().deleted, vec![(GENERAL, 777)]);
    }

    /// #521, #526: an edit changes the text of a message of the bot and
    /// marks it as edited. A failed edit says so. "Typing" goes out, and a
    /// stop sends nothing.
    #[tokio::test]
    async fn the_bot_edits_its_message_and_shows_that_it_types() {
        let api = Arc::new(FakeDiscordApi::guild_fixture());
        let (mut adapter, tx, mut rx, _) = connected(Arc::clone(&api)).await;
        let id = conversation_id(GUILD, GENERAL);
        let edit = |body: &str| AdapterCommand::EditMessage {
            protocol: ProtocolId::Discord,
            conversation_id: id.clone(),
            message_id: "discord:777".into(),
            body: body.into(),
        };
        adapter.handle(edit("new text"), &tx).expect("edit");
        let events = until(&mut rx, |event| {
            matches!(event, AdapterEvent::MessageEdited { .. })
        })
        .await;
        assert!(events.iter().any(|event| matches!(
            event,
            AdapterEvent::MessageBody { message_id, body, .. }
                if message_id == "discord:777" && body == "new text"
        )));
        assert_eq!(
            api.state().edited,
            vec![(GENERAL, 777, "new text".to_string())]
        );

        api.state().next_error = Some(super::api::DiscordApiError::Rejected);
        adapter.handle(edit("more"), &tx).expect("edit");
        let events = until(&mut rx, |event| {
            matches!(event, AdapterEvent::CommandFailed { .. })
        })
        .await;
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, AdapterEvent::MessageEdited { .. }))
        );

        for typing in [true, false] {
            adapter
                .handle(
                    AdapterCommand::SetTyping {
                        protocol: ProtocolId::Discord,
                        conversation_id: id.clone(),
                        topic: None,
                        typing,
                    },
                    &tx,
                )
                .expect("typing");
        }
        for _ in 0..50 {
            if !api.state().typed.is_empty() {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(api.state().typed, vec![GENERAL]);
    }

    /// Twelve photos go out as two messages of 10 and 2 files. The text goes
    /// with the first message. One answer names the request.
    #[tokio::test(flavor = "multi_thread")]
    async fn photos_go_out_ten_in_one_message() {
        let folder =
            std::env::temp_dir().join(format!("thinwire-discord-media-{}", std::process::id()));
        std::fs::create_dir_all(&folder).expect("folder");
        let files: Vec<crate::media::OutgoingFile> = (0..12)
            .map(|n| {
                let path = folder.join(format!("{n}.png"));
                std::fs::write(&path, [n as u8; 4]).expect("file");
                crate::media::OutgoingFile::new(path).expect("photo")
            })
            .collect();
        let api = Arc::new(FakeDiscordApi::guild_fixture());
        let (mut adapter, tx, mut rx, _) = connected(Arc::clone(&api)).await;
        let id = conversation_id(GUILD, GENERAL);
        adapter
            .handle(
                AdapterCommand::SendMedia {
                    protocol: ProtocolId::Discord,
                    conversation_id: id.clone(),
                    topic: None,
                    files,
                    caption: "trip".into(),
                    request: 3,
                },
                &tx,
            )
            .expect("send");
        let events = until(&mut rx, |event| {
            matches!(event, AdapterEvent::MessageReplaced { .. })
        })
        .await;
        assert!(
            events
                .iter()
                .any(|event| matches!(event, AdapterEvent::SendAccepted { request: 3, .. }))
        );
        let sent = api.state().sent_files.clone();
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0].1, "trip");
        assert_eq!(sent[0].2.len(), 10);
        assert_eq!(sent[1].1, "");
        assert_eq!(sent[1].2, vec!["10.png".to_string(), "11.png".to_string()]);
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[tokio::test]
    async fn an_empty_send_is_refused_and_a_blank_echo_keeps_the_posted_text() {
        let api = Arc::new(FakeDiscordApi::guild_fixture());
        let (mut adapter, tx, mut rx, _) = connected(Arc::clone(&api)).await;
        let id = conversation_id(GUILD, GENERAL);
        adapter
            .handle(
                AdapterCommand::SendText {
                    protocol: ProtocolId::Discord,
                    conversation_id: id.clone(),
                    body: "   ".into(),
                    request: 4,
                    reply_to: None,
                },
                &tx,
            )
            .expect("empty send");
        let refused = until(&mut rx, |event| {
            matches!(event, AdapterEvent::SendRejected { request: 4, .. })
        })
        .await;
        assert!(
            refused
                .iter()
                .any(|event| matches!(event, AdapterEvent::SendRejected { request: 4, .. }))
        );
        assert!(api.state().sent.is_empty());

        api.state().echo_empty_content = true;
        adapter
            .handle(
                AdapterCommand::SendText {
                    protocol: ProtocolId::Discord,
                    conversation_id: id,
                    body: "kept text".into(),
                    request: 5,
                    reply_to: None,
                },
                &tx,
            )
            .expect("send");
        let events = until(&mut rx, |event| {
            matches!(event, AdapterEvent::MessageReplaced { .. })
        })
        .await;
        let Some(AdapterEvent::MessageReplaced { message, .. }) = events.last() else {
            panic!("replace event");
        };
        assert_eq!(message.body, "kept text");
        assert_eq!(api.state().sent, vec![(GENERAL, "kept text".to_string())]);
    }

    #[tokio::test]
    async fn a_successful_send_drops_the_retry_body() {
        let api = Arc::new(FakeDiscordApi::guild_fixture());
        let (mut adapter, tx, mut rx, _) = connected(Arc::clone(&api)).await;
        let id = conversation_id(GUILD, GENERAL);
        adapter
            .handle(
                AdapterCommand::SendText {
                    protocol: ProtocolId::Discord,
                    conversation_id: id.clone(),
                    body: "posted once".into(),
                    request: 1,
                    reply_to: None,
                },
                &tx,
            )
            .expect("send");
        let sent = until(&mut rx, |event| {
            matches!(event, AdapterEvent::MessageReplaced { .. })
        })
        .await;
        let pending = sent
            .iter()
            .find_map(|event| match event {
                AdapterEvent::MessageReplaced { old_id, .. } => Some(old_id.clone()),
                _ => None,
            })
            .expect("pending id");
        adapter
            .handle(
                AdapterCommand::Connect {
                    protocol: ProtocolId::Discord,
                },
                &tx,
            )
            .expect("reconnect");
        let _ = inbox_loaded(&mut rx).await;
        adapter
            .handle(
                AdapterCommand::ResendMessage {
                    protocol: ProtocolId::Discord,
                    conversation_id: id,
                    message_id: pending,
                    request: 2,
                },
                &tx,
            )
            .expect("retry");
        let retried = until(&mut rx, |event| {
            matches!(event, AdapterEvent::SendRejected { request: 2, .. })
        })
        .await;
        assert!(!retried.iter().any(|event| matches!(
            event,
            AdapterEvent::SendAccepted { .. } | AdapterEvent::MessageReplaced { .. }
        )));
        assert_eq!(api.state().sent.len(), 1);
    }

    #[tokio::test]
    async fn pending_send_uses_the_local_clock_so_it_sorts_after_history() {
        let hold = Arc::new(Notify::new());
        let mut fake = FakeDiscordApi::guild_fixture();
        fake.hold_send = Some(Arc::clone(&hold));
        let (mut adapter, tx, mut rx, _) = connected(Arc::new(fake)).await;
        let id = conversation_id(GUILD, GENERAL);
        let before = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_secs() as i64;
        adapter
            .handle(
                AdapterCommand::SendText {
                    protocol: ProtocolId::Discord,
                    conversation_id: id,
                    body: "still sending".into(),
                    request: 1,
                    reply_to: None,
                },
                &tx,
            )
            .expect("pending");
        let events = until(&mut rx, |event| {
            matches!(event, AdapterEvent::MessageReceived { .. })
        })
        .await;
        let pending = messages(&events);
        assert_eq!(pending.len(), 1);
        let after = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_secs() as i64;
        assert!(
            pending[0].sent_at >= before && pending[0].sent_at <= after,
            "pending sent_at {} is the local clock",
            pending[0].sent_at
        );
        let history_at = inbox::snowflake_unix_seconds(3);
        assert!(
            pending[0].sent_at > history_at,
            "pending row sorts after channel history"
        );
        hold.notify_waiters();
    }

    /// Codex r4132922551 on #157: a reconnect stops new work, but each send
    /// in flight still gets its real result. Both sends went out, so both
    /// end as `SendAccepted` and their rows are replaced, not removed.
    #[tokio::test]
    async fn a_reconnect_keeps_the_results_of_sends_in_flight() {
        let hold = Arc::new(Notify::new());
        let mut fake = FakeDiscordApi::guild_fixture();
        fake.hold_send = Some(Arc::clone(&hold));
        let (mut adapter, tx, mut rx, _) = connected(Arc::new(fake)).await;
        let id = conversation_id(GUILD, GENERAL);
        for request in [4_u64, 9] {
            adapter
                .handle(
                    AdapterCommand::SendText {
                        protocol: ProtocolId::Discord,
                        conversation_id: id.clone(),
                        body: format!("queued {request}"),
                        request,
                        reply_to: None,
                    },
                    &tx,
                )
                .expect("queued");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        adapter
            .handle(
                AdapterCommand::Connect {
                    protocol: ProtocolId::Discord,
                },
                &tx,
            )
            .expect("reconnect");
        tokio::time::sleep(Duration::from_millis(30)).await;
        let early = drain(&mut rx);
        assert!(
            !early.iter().any(|event| matches!(
                event,
                AdapterEvent::SendRejected { .. } | AdapterEvent::MessagesRemoved { .. }
            )),
            "a live HTTP send stays pending until Discord answers"
        );
        hold.notify_waiters();
        let mut events = until(&mut rx, |event| {
            matches!(event, AdapterEvent::SendAccepted { request: 9, .. })
        })
        .await;
        // The row of request 9 is replaced right after its `SendAccepted`.
        tokio::time::sleep(Duration::from_millis(20)).await;
        events.extend(drain(&mut rx));
        let accepted: Vec<u64> = events
            .iter()
            .filter_map(|event| match event {
                AdapterEvent::SendAccepted { request, .. } => Some(*request),
                _ => None,
            })
            .collect();
        assert_eq!(accepted, vec![4, 9]);
        let pending: Vec<&str> = early
            .iter()
            .filter_map(|event| match event {
                AdapterEvent::MessageReceived { message } if message.id.contains(":pending:") => {
                    Some(message.id.as_str())
                }
                _ => None,
            })
            .collect();
        let replaced: Vec<&str> = events
            .iter()
            .filter_map(|event| match event {
                AdapterEvent::MessageReplaced { old_id, .. } => Some(old_id.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(pending, vec!["discord:pending:2:1", "discord:pending:2:2"]);
        assert_eq!(replaced, pending);
        assert!(!events.iter().any(|event| matches!(
            event,
            AdapterEvent::SendRejected { .. } | AdapterEvent::MessagesRemoved { .. }
        )));
        adapter
            .handle(
                AdapterCommand::SendText {
                    protocol: ProtocolId::Discord,
                    conversation_id: id,
                    body: "after reconnect".into(),
                    request: 11,
                    reply_to: None,
                },
                &tx,
            )
            .expect("new pending");
        let later = until(&mut rx, |event| {
            matches!(
                event,
                AdapterEvent::MessageReceived { message, .. } if message.id.contains(":pending:")
            )
        })
        .await;
        let new_id = messages(&later)[0].id.as_str();
        assert!(
            !pending.contains(&new_id),
            "a replacement session does not reuse a pending id"
        );
        hold.notify_waiters();
    }

    #[tokio::test]
    async fn failed_send_marks_the_row_and_a_retry_posts_it_again() {
        let api = Arc::new(FakeDiscordApi::guild_fixture());
        api.state().send_error = Some(api::DiscordApiError::Forbidden);
        let (mut adapter, tx, mut rx, _) = connected(Arc::clone(&api)).await;
        let conversation_id = conversation_id(GUILD, GENERAL);
        adapter
            .handle(
                AdapterCommand::SendText {
                    protocol: ProtocolId::Discord,
                    conversation_id: conversation_id.clone(),
                    body: "blocked".into(),
                    request: 0,
                    reply_to: None,
                },
                &tx,
            )
            .expect("queued");
        let events = until(&mut rx, is_ready).await;
        let pending = messages(&events)[0].id.clone();
        assert!(events.iter().any(|event| matches!(
            event,
            AdapterEvent::MessageDelivery {
                message_id,
                delivery: crate::Delivery::Failed,
                ..
            } if message_id == &pending
        )));
        assert!(
            events
                .iter()
                .any(|event| matches!(event, AdapterEvent::SendRejected { request: 0, .. }))
        );
        api.state().send_error = None;
        adapter
            .handle(
                AdapterCommand::ResendMessage {
                    protocol: ProtocolId::Discord,
                    conversation_id: conversation_id.clone(),
                    message_id: pending.clone(),
                    request: 3,
                },
                &tx,
            )
            .expect("retry");
        let retried = until(&mut rx, |event| {
            matches!(event, AdapterEvent::MessageReplaced { .. })
        })
        .await;
        assert!(
            retried
                .iter()
                .any(|event| matches!(event, AdapterEvent::SendAccepted { request: 3, .. }))
        );
        assert!(retried.iter().any(|event| matches!(
            event,
            AdapterEvent::MessageReplaced { old_id, message, .. }
                if old_id == &pending && message.body == "blocked"
        )));
        assert_eq!(api.state().sent, vec![(GENERAL, "blocked".to_string())]);
    }

    #[tokio::test]
    async fn retry_after_reconnect_posts_the_failed_body() {
        let api = Arc::new(FakeDiscordApi::guild_fixture());
        api.state().send_error = Some(api::DiscordApiError::Forbidden);
        let (mut adapter, tx, mut rx, _) = connected(Arc::clone(&api)).await;
        let id = conversation_id(GUILD, GENERAL);
        adapter
            .handle(
                AdapterCommand::SendText {
                    protocol: ProtocolId::Discord,
                    conversation_id: id.clone(),
                    body: "try later".into(),
                    request: 1,
                    reply_to: None,
                },
                &tx,
            )
            .expect("queued");
        let events = until(&mut rx, is_ready).await;
        let pending = messages(&events)[0].id.clone();
        api.state().send_error = None;
        adapter
            .handle(
                AdapterCommand::Connect {
                    protocol: ProtocolId::Discord,
                },
                &tx,
            )
            .expect("reconnect");
        let _ = inbox_loaded(&mut rx).await;
        adapter
            .handle(
                AdapterCommand::ResendMessage {
                    protocol: ProtocolId::Discord,
                    conversation_id: id,
                    message_id: pending,
                    request: 4,
                },
                &tx,
            )
            .expect("retry");
        let retried = until(&mut rx, |event| {
            matches!(event, AdapterEvent::MessageReplaced { .. })
        })
        .await;
        assert!(
            retried
                .iter()
                .any(|event| matches!(event, AdapterEvent::SendAccepted { request: 4, .. }))
        );
        assert_eq!(api.state().sent, vec![(GENERAL, "try later".to_string())]);
    }

    /// Codex r4130981018 on #157: the owner gets a send after its handle is
    /// gone (Disconnect right after SendText). The send gets `SendRejected`,
    /// and no optimistic row stays pending.
    #[tokio::test]
    async fn a_send_right_before_a_disconnect_leaves_no_pending_row() {
        let api = Arc::new(FakeDiscordApi::guild_fixture());
        let (mut adapter, tx, mut rx, _) = connected(Arc::clone(&api)).await;
        // The previews are done, so no task holds the owner's sender.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let _ = drain(&mut rx);
        adapter
            .handle(
                AdapterCommand::SendText {
                    protocol: ProtocolId::Discord,
                    conversation_id: conversation_id(GUILD, GENERAL),
                    body: "just before".into(),
                    request: 3,
                    reply_to: None,
                },
                &tx,
            )
            .expect("send");
        adapter
            .handle(
                AdapterCommand::Disconnect {
                    protocol: ProtocolId::Discord,
                },
                &tx,
            )
            .expect("disconnect");
        let mut events = until(&mut rx, |event| {
            matches!(event, AdapterEvent::SendRejected { request: 3, .. })
        })
        .await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        events.extend(drain(&mut rx));
        let removed: Vec<String> = events
            .iter()
            .filter_map(|event| match event {
                AdapterEvent::MessagesRemoved { message_ids, .. } => Some(message_ids.clone()),
                _ => None,
            })
            .flatten()
            .collect();
        for row in messages(&events) {
            assert!(
                !row.id.contains(":pending:") || removed.contains(&row.id),
                "the optimistic row {} stays pending",
                row.id
            );
        }
        let results = events
            .iter()
            .filter(|event| {
                matches!(
                    event,
                    AdapterEvent::SendAccepted { request: 3, .. }
                        | AdapterEvent::SendRejected { request: 3, .. }
                )
            })
            .count();
        assert_eq!(results, 1, "the send has one result");
    }

    /// Codex r4131954091 on #157: Disconnect while a channel list and a
    /// history page are in flight. The owner emits the disconnected state
    /// after its work in flight, and no event of the old session follows it.
    #[tokio::test]
    async fn nothing_of_the_old_session_follows_a_disconnect() {
        let channels = Arc::new(Notify::new());
        let history = Arc::new(Notify::new());
        let mut fake = FakeDiscordApi::guild_fixture();
        fake.hold_history = Some(Arc::clone(&history));
        let api = Arc::new(fake);
        let (mut adapter, tx, mut rx, _) = connected(Arc::clone(&api)).await;
        api.state().hold_channels = Some(Arc::clone(&channels));
        adapter
            .handle(
                AdapterCommand::LoadChats {
                    protocol: ProtocolId::Discord,
                },
                &tx,
            )
            .expect("reload");
        adapter
            .handle(
                AdapterCommand::OpenChat {
                    protocol: ProtocolId::Discord,
                    conversation_id: conversation_id(GUILD, GENERAL),
                },
                &tx,
            )
            .expect("open");
        // Both calls wait at their holds.
        tokio::time::sleep(Duration::from_millis(30)).await;
        adapter
            .handle(
                AdapterCommand::Disconnect {
                    protocol: ProtocolId::Discord,
                },
                &tx,
            )
            .expect("disconnect");
        let _ = until(&mut rx, is_unlinked).await;
        channels.notify_waiters();
        history.notify_waiters();
        tokio::time::sleep(Duration::from_millis(50)).await;
        let late = drain(&mut rx);
        assert!(late.is_empty(), "an event after the disconnect: {late:?}");
    }

    /// Codex r4132922551 on #157: a send that goes out while a disconnect
    /// waits ends as `SendAccepted`, before `Unlinked`.
    #[tokio::test]
    async fn a_send_that_goes_out_during_a_disconnect_is_accepted() {
        let hold = Arc::new(Notify::new());
        let mut fake = FakeDiscordApi::guild_fixture();
        fake.hold_send = Some(Arc::clone(&hold));
        let api = Arc::new(fake);
        let (mut adapter, tx, mut rx, _) = connected(Arc::clone(&api)).await;
        adapter
            .handle(
                AdapterCommand::SendText {
                    protocol: ProtocolId::Discord,
                    conversation_id: conversation_id(GUILD, GENERAL),
                    body: "went out".into(),
                    request: 1,
                    reply_to: None,
                },
                &tx,
            )
            .expect("send");
        sends_at_hold(&api, 1).await;
        adapter
            .handle(
                AdapterCommand::Disconnect {
                    protocol: ProtocolId::Discord,
                },
                &tx,
            )
            .expect("disconnect");
        tokio::time::sleep(Duration::from_millis(20)).await;
        hold.notify_waiters();
        let events = until(&mut rx, is_unlinked).await;
        let accepted = position(&events, |event| {
            matches!(event, AdapterEvent::SendAccepted { request: 1, .. })
        })
        .expect("the send that went out is accepted");
        assert!(accepted < position(&events, is_unlinked).expect("unlinked"));
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, AdapterEvent::SendRejected { request: 1, .. }))
        );
    }

    /// Codex r4132725575 on #157: Disconnect, then Connect before the old
    /// owner handles the disconnect. The new session links, and the old
    /// owner's disconnected state does not unlink it later.
    #[tokio::test]
    async fn a_stale_disconnect_does_not_unlink_the_new_session() {
        let api = Arc::new(FakeDiscordApi::guild_fixture());
        let (mut adapter, tx, mut rx, _) = connected(Arc::clone(&api)).await;
        let parked = adapter.session.as_ref().expect("session").park().await;
        adapter
            .handle(
                AdapterCommand::Disconnect {
                    protocol: ProtocolId::Discord,
                },
                &tx,
            )
            .expect("disconnect");
        adapter
            .handle(
                AdapterCommand::Connect {
                    protocol: ProtocolId::Discord,
                },
                &tx,
            )
            .expect("reconnect");
        let _ = inbox_loaded(&mut rx).await;
        parked.release();
        tokio::time::sleep(Duration::from_millis(50)).await;
        let late = drain(&mut rx);
        assert!(
            !late.iter().any(is_unlinked),
            "the old owner's disconnect unlinked the new session: {late:?}"
        );
        let id = conversation_id(GUILD, GENERAL);
        adapter
            .handle(
                AdapterCommand::OpenChat {
                    protocol: ProtocolId::Discord,
                    conversation_id: id.clone(),
                },
                &tx,
            )
            .expect("the new session stays linked");
        let opened = until(&mut rx, |event| {
            matches!(
                event,
                AdapterEvent::HistoryLoaded { conversation_id, .. } if conversation_id == &id
            )
        })
        .await;
        assert!(!opened.iter().any(is_unlinked));
    }

    /// Codex r4139429691: a disconnect that loses the race with reconnect
    /// drops its channel hold. Repeated cycles do not accumulate owners.
    #[tokio::test]
    async fn a_stale_disconnect_drops_the_detached_owner() {
        let api = Arc::new(FakeDiscordApi::guild_fixture());
        let (mut adapter, tx, mut rx, _) = connected(Arc::clone(&api)).await;
        let baseline = stable_api_users(&api).await;
        for _ in 0..3 {
            let parked = adapter.session.as_ref().expect("session").park().await;
            adapter
                .handle(
                    AdapterCommand::Disconnect {
                        protocol: ProtocolId::Discord,
                    },
                    &tx,
                )
                .expect("disconnect");
            adapter
                .handle(
                    AdapterCommand::Connect {
                        protocol: ProtocolId::Discord,
                    },
                    &tx,
                )
                .expect("reconnect");
            let _ = inbox_loaded(&mut rx).await;
            parked.release();
        }
        wait_for_api_users(&api, baseline).await;
    }

    /// Codex r4139429691: the disconnect was current, then a reconnect wins
    /// before the settle wait ends. The old owner still releases its hold
    /// once the in-flight send is answered.
    #[tokio::test]
    async fn a_disconnect_that_becomes_stale_drops_the_sender() {
        let history = Arc::new(Notify::new());
        let history_arrived = Arc::new(Notify::new());
        let send = Arc::new(Notify::new());
        let mut fake = FakeDiscordApi::guild_fixture();
        fake.hold_history = Some(Arc::clone(&history));
        fake.history_at_hold = Some(Arc::clone(&history_arrived));
        fake.hold_send = Some(Arc::clone(&send));
        let api = Arc::new(fake);
        let (mut adapter, tx, mut rx, _) = connected(Arc::clone(&api)).await;
        let baseline = stable_api_users(&api).await;
        adapter
            .handle(
                AdapterCommand::OpenChat {
                    protocol: ProtocolId::Discord,
                    conversation_id: conversation_id(GUILD, GENERAL),
                },
                &tx,
            )
            .expect("open");
        tokio::time::timeout(Duration::from_secs(2), history_arrived.notified())
            .await
            .expect("history is in flight");
        adapter
            .handle(
                AdapterCommand::SendText {
                    protocol: ProtocolId::Discord,
                    conversation_id: conversation_id(GUILD, GENERAL),
                    body: "in flight".into(),
                    request: 3,
                    reply_to: None,
                },
                &tx,
            )
            .expect("send");
        sends_at_hold(&api, 1).await;
        let _ = drain(&mut rx);
        adapter
            .handle(
                AdapterCommand::Disconnect {
                    protocol: ProtocolId::Discord,
                },
                &tx,
            )
            .expect("disconnect");
        let _ = until(&mut rx, |event| {
            matches!(event, AdapterEvent::HistoryLoaded { .. })
        })
        .await;
        adapter
            .handle(
                AdapterCommand::Connect {
                    protocol: ProtocolId::Discord,
                },
                &tx,
            )
            .expect("reconnect");
        let _ = inbox_loaded(&mut rx).await;
        history.notify_waiters();
        send.notify_waiters();
        wait_for_api_users(&api, baseline).await;
    }

    /// Codex r4132922551 on #157: the HTTP call already succeeded and queued
    /// `SendDone`. Disconnect then sets the shared retired flag before the
    /// owner handles that result. The send stays accepted. `retire` on a
    /// reconnect sets the same flag.
    #[tokio::test]
    async fn a_send_queued_before_disconnect_is_still_accepted() {
        let hold = Arc::new(Notify::new());
        let pause = Arc::new(SendResultPause::default());
        let mut fake = FakeDiscordApi::guild_fixture();
        fake.hold_send = Some(Arc::clone(&hold));
        fake.send_result_pause = Some(Arc::clone(&pause));
        let api = Arc::new(fake);
        let (mut adapter, tx, mut rx, _) = connected(Arc::clone(&api)).await;
        let _ = drain(&mut rx);
        let id = conversation_id(GUILD, GENERAL);
        adapter
            .handle(
                AdapterCommand::SendText {
                    protocol: ProtocolId::Discord,
                    conversation_id: id,
                    body: "already out".into(),
                    request: 4,
                    reply_to: None,
                },
                &tx,
            )
            .expect("send");
        let sent = until(&mut rx, |event| {
            matches!(event, AdapterEvent::MessageReceived { .. })
        })
        .await;
        let row = messages(&sent)
            .iter()
            .find(|message| message.id.contains(":pending:"))
            .map(|message| message.id.clone())
            .expect("pending row");
        sends_at_hold(&api, 1).await;
        let parked = adapter.session.as_ref().expect("session").park().await;
        hold.notify_one();
        tokio::time::timeout(Duration::from_secs(2), pause.arrived.notified())
            .await
            .expect("SendDone is queued");
        adapter
            .handle(
                AdapterCommand::Disconnect {
                    protocol: ProtocolId::Discord,
                },
                &tx,
            )
            .expect("disconnect");
        parked.release();
        pause.release.notify_waiters();
        let events = until(&mut rx, is_unlinked).await;
        let accepted = position(&events, |event| {
            matches!(event, AdapterEvent::SendAccepted { request: 4, .. })
        })
        .expect("a send Discord already accepted stays accepted");
        assert!(accepted < position(&events, is_unlinked).expect("unlinked"));
        assert!(events.iter().any(|event| matches!(
            event,
            AdapterEvent::MessageReplaced { old_id, message, .. }
                if old_id == &row && message.body == "already out"
        )));
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, AdapterEvent::SendRejected { request: 4, .. })),
            "the accepted send was rejected: {events:?}"
        );
        assert!(
            !events.iter().any(|event| matches!(
                event,
                AdapterEvent::MessagesRemoved { message_ids, .. } if message_ids.contains(&row)
            )),
            "the accepted row was removed: {events:?}"
        );
    }

    /// Codex r4132922551 on #157: a `SendDone` queued before the owner reads
    /// it, then a reconnect. The send stays `SendAccepted`, and the row is
    /// replaced. This is the one test for that reconnect case.
    #[tokio::test]
    async fn a_send_queued_before_reconnect_is_still_accepted() {
        let hold = Arc::new(Notify::new());
        let pause = Arc::new(SendResultPause::default());
        let mut fake = FakeDiscordApi::guild_fixture();
        fake.hold_send = Some(Arc::clone(&hold));
        fake.send_result_pause = Some(Arc::clone(&pause));
        let api = Arc::new(fake);
        let (mut adapter, tx, mut rx, _) = connected(Arc::clone(&api)).await;
        let _ = drain(&mut rx);
        adapter
            .handle(
                AdapterCommand::SendText {
                    protocol: ProtocolId::Discord,
                    conversation_id: conversation_id(GUILD, GENERAL),
                    body: "already out".into(),
                    request: 4,
                    reply_to: None,
                },
                &tx,
            )
            .expect("send");
        sends_at_hold(&api, 1).await;
        let parked = adapter.session.as_ref().expect("session").park().await;
        hold.notify_one();
        tokio::time::timeout(Duration::from_secs(2), pause.arrived.notified())
            .await
            .expect("SendDone is queued");
        adapter
            .handle(
                AdapterCommand::Connect {
                    protocol: ProtocolId::Discord,
                },
                &tx,
            )
            .expect("reconnect");
        parked.release();
        pause.release.notify_waiters();
        // `SendAccepted` is queued before `MessageReplaced`, so keep reading.
        let mut events = until(&mut rx, |event| {
            matches!(
                event,
                AdapterEvent::SendAccepted { request: 4, .. }
                    | AdapterEvent::SendRejected { request: 4, .. }
            )
        })
        .await;
        events.extend(drain(&mut rx));
        assert!(
            events
                .iter()
                .any(|event| matches!(event, AdapterEvent::SendAccepted { request: 4, .. })),
            "a send Discord already accepted was rejected: {events:?}"
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, AdapterEvent::SendRejected { request: 4, .. })),
            "a send Discord already accepted was rejected: {events:?}"
        );
        assert!(events.iter().any(|event| matches!(
            event,
            AdapterEvent::MessageReplaced { message, .. } if message.body == "already out"
        )));
    }

    /// Codex r4132922561 on #157: Disconnect, then Connect with the bot token
    /// gone, before the old owner handles the disconnect. The missing-token
    /// status stays. The old owner does not overwrite it with "disconnected".
    #[tokio::test]
    async fn a_missing_token_connect_beats_a_stale_disconnect() {
        let api = Arc::new(FakeDiscordApi::guild_fixture());
        let (mut adapter, vault) = fake_adapter(Arc::clone(&api), Some(FIXTURE_TOKEN));
        let (tx, mut rx) = unbounded_channel();
        adapter
            .handle(
                AdapterCommand::Connect {
                    protocol: ProtocolId::Discord,
                },
                &tx,
            )
            .expect("connect");
        let _ = inbox_loaded(&mut rx).await;
        let parked = adapter.session.as_ref().expect("session").park().await;
        adapter
            .handle(
                AdapterCommand::Disconnect {
                    protocol: ProtocolId::Discord,
                },
                &tx,
            )
            .expect("disconnect");
        vault.set_bot_token("");
        adapter
            .handle(
                AdapterCommand::Connect {
                    protocol: ProtocolId::Discord,
                },
                &tx,
            )
            .expect("reconnect");
        let early = drain(&mut rx);
        assert!(
            early.iter().any(|event| matches!(
                event,
                AdapterEvent::Status { detail, .. } if detail.contains(BOT_TOKEN_MISSING)
            )),
            "missing-token status: {early:?}"
        );
        parked.release();
        tokio::time::sleep(Duration::from_millis(50)).await;
        let late = drain(&mut rx);
        let statuses: Vec<&str> = early
            .iter()
            .chain(late.iter())
            .filter_map(|event| match event {
                AdapterEvent::Status { detail, .. } => Some(detail.as_str()),
                _ => None,
            })
            .collect();
        assert!(
            statuses
                .last()
                .is_some_and(|detail| detail.contains(BOT_TOKEN_MISSING)),
            "the old owner overwrote the missing-token status: {statuses:?}"
        );
    }

    /// Codex r4132922561 on #157: a refused connect after Disconnect also
    /// moves the active generation. The delayed owner does not emit
    /// "disconnected" over that refusal. The refusal emits its own `Unlinked`,
    /// because that move suppressed the old owner's.
    #[tokio::test]
    async fn a_refused_connect_beats_a_stale_disconnect() {
        let api = Arc::new(FakeDiscordApi::guild_fixture());
        let (mut adapter, vault) = fake_adapter(Arc::clone(&api), Some(FIXTURE_TOKEN));
        let (tx, mut rx) = unbounded_channel();
        adapter
            .handle(
                AdapterCommand::Connect {
                    protocol: ProtocolId::Discord,
                },
                &tx,
            )
            .expect("connect");
        let _ = inbox_loaded(&mut rx).await;
        let parked = adapter.session.as_ref().expect("session").park().await;
        adapter
            .handle(
                AdapterCommand::Disconnect {
                    protocol: ProtocolId::Discord,
                },
                &tx,
            )
            .expect("disconnect");
        vault.set_bot_token("Bearer oauth-fixture");
        adapter
            .handle(
                AdapterCommand::Connect {
                    protocol: ProtocolId::Discord,
                },
                &tx,
            )
            .expect("a refused token emits its status and returns");
        let early = drain(&mut rx);
        assert!(
            early.iter().any(is_unlinked),
            "a refused connect emits Unlinked before the old owner runs: {early:?}"
        );
        assert!(
            early.iter().any(|event| matches!(
                event,
                AdapterEvent::Status {
                    status: AdapterStatus::Refused,
                    detail,
                    ..
                } if detail.contains(USER_TOKEN_REFUSAL)
            )),
            "a refused connect emits Refused: {early:?}"
        );
        parked.release();
        tokio::time::sleep(Duration::from_millis(50)).await;
        let late = drain(&mut rx);
        assert!(
            !late
                .iter()
                .any(|event| matches!(event, AdapterEvent::Status { .. }) || is_unlinked(event)),
            "the old owner overwrote the refusal: {late:?}"
        );
    }

    /// Codex r4132922561 on #157: the user-account refusal is a connect that
    /// starts no session. It still moves the active generation, and it emits
    /// `Unlinked` itself so the delayed owner cannot be the only unlink.
    #[tokio::test]
    async fn a_user_account_connect_beats_a_stale_disconnect() {
        let api = Arc::new(FakeDiscordApi::guild_fixture());
        let (mut adapter, _vault) = fake_adapter(Arc::clone(&api), Some(FIXTURE_TOKEN));
        let (tx, mut rx) = unbounded_channel();
        adapter
            .handle(
                AdapterCommand::Connect {
                    protocol: ProtocolId::Discord,
                },
                &tx,
            )
            .expect("connect");
        let _ = inbox_loaded(&mut rx).await;
        let parked = adapter.session.as_ref().expect("session").park().await;
        adapter
            .handle(
                AdapterCommand::Disconnect {
                    protocol: ProtocolId::Discord,
                },
                &tx,
            )
            .expect("disconnect");
        let err = adapter
            .handle(
                AdapterCommand::ConnectDiscord {
                    mode: DiscordAuthMode::UserAccount,
                },
                &tx,
            )
            .unwrap_err();
        assert!(matches!(
            err,
            AdapterError::Refused {
                protocol: ProtocolId::Discord,
                ..
            }
        ));
        let early = drain(&mut rx);
        assert!(
            early.iter().any(is_unlinked),
            "a user-account refusal emits Unlinked before the old owner runs: {early:?}"
        );
        parked.release();
        tokio::time::sleep(Duration::from_millis(50)).await;
        let late = drain(&mut rx);
        assert!(
            !late
                .iter()
                .any(|event| matches!(event, AdapterEvent::Status { .. }) || is_unlinked(event)),
            "the old owner overwrote the refusal: {late:?}"
        );
    }

    /// #174 item 2: a parked owner, released after a new session starts,
    /// emits no HistoryLoaded, SendRejected, or MessagesRemoved.
    #[tokio::test]
    async fn a_stale_disconnect_settles_nothing_on_the_new_session() {
        let history = Arc::new(Notify::new());
        let history_arrived = Arc::new(Notify::new());
        let send = Arc::new(Notify::new());
        let mut fake = FakeDiscordApi::guild_fixture();
        fake.hold_history = Some(Arc::clone(&history));
        fake.history_at_hold = Some(Arc::clone(&history_arrived));
        fake.hold_send = Some(Arc::clone(&send));
        let api = Arc::new(fake);
        let (mut adapter, tx, mut rx, _) = connected(Arc::clone(&api)).await;
        let _ = drain(&mut rx);
        adapter
            .handle(
                AdapterCommand::OpenChat {
                    protocol: ProtocolId::Discord,
                    conversation_id: conversation_id(GUILD, GENERAL),
                },
                &tx,
            )
            .expect("open");
        tokio::time::timeout(Duration::from_secs(2), history_arrived.notified())
            .await
            .expect("history is in flight");
        adapter
            .handle(
                AdapterCommand::SendText {
                    protocol: ProtocolId::Discord,
                    conversation_id: conversation_id(GUILD, GENERAL),
                    body: "in flight".into(),
                    request: 3,
                    reply_to: None,
                },
                &tx,
            )
            .expect("send");
        sends_at_hold(&api, 1).await;
        let parked = adapter.session.as_ref().expect("session").park().await;
        adapter
            .handle(
                AdapterCommand::Disconnect {
                    protocol: ProtocolId::Discord,
                },
                &tx,
            )
            .expect("disconnect");
        adapter
            .handle(
                AdapterCommand::Connect {
                    protocol: ProtocolId::Discord,
                },
                &tx,
            )
            .expect("reconnect");
        let _ = inbox_loaded(&mut rx).await;
        parked.release();
        tokio::time::sleep(Duration::from_millis(50)).await;
        let late = drain(&mut rx);
        assert!(
            late.iter().all(|event| !matches!(
                event,
                AdapterEvent::HistoryLoaded { .. }
                    | AdapterEvent::SendRejected { .. }
                    | AdapterEvent::MessagesRemoved { .. }
            )),
            "the old owner settled the new session: {late:?}"
        );
    }

    /// #174 item 5: a send accepted across a reconnect leaves no row text.
    #[tokio::test]
    async fn an_accepted_send_across_a_reconnect_keeps_no_row_text() {
        let hold = Arc::new(Notify::new());
        let mut fake = FakeDiscordApi::guild_fixture();
        fake.hold_send = Some(Arc::clone(&hold));
        let api = Arc::new(fake);
        let (mut adapter, tx, mut rx, _) = connected(Arc::clone(&api)).await;
        let _ = drain(&mut rx);
        adapter
            .handle(
                AdapterCommand::SendText {
                    protocol: ProtocolId::Discord,
                    conversation_id: conversation_id(GUILD, GENERAL),
                    body: "kept".into(),
                    request: 1,
                    reply_to: None,
                },
                &tx,
            )
            .expect("send");
        sends_at_hold(&api, 1).await;
        let pending = messages(&drain(&mut rx))
            .into_iter()
            .find(|message| message.id.starts_with("discord:pending:"))
            .expect("pending row")
            .id
            .clone();
        adapter
            .handle(
                AdapterCommand::Connect {
                    protocol: ProtocolId::Discord,
                },
                &tx,
            )
            .expect("reconnect");
        let _ = inbox_loaded(&mut rx).await;
        hold.notify_waiters();
        let _ = until(&mut rx, |event| {
            matches!(event, AdapterEvent::SendAccepted { request: 1, .. })
        })
        .await;
        adapter
            .handle(
                AdapterCommand::ResendMessage {
                    protocol: ProtocolId::Discord,
                    conversation_id: conversation_id(GUILD, GENERAL),
                    message_id: pending,
                    request: 9,
                },
                &tx,
            )
            .expect("resend");
        settled(&adapter).await;
        let events = drain(&mut rx);
        assert!(
            events
                .iter()
                .any(|event| matches!(event, AdapterEvent::SendRejected { request: 9, .. }))
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, AdapterEvent::SendAccepted { request: 9, .. }))
        );
        assert_eq!(api.state().sent.len(), 1);
    }

    /// #174 item 6: a message accepted across a reconnect is in the new
    /// session's history, so a later page that omits it is removed.
    #[tokio::test]
    async fn an_accepted_send_across_a_reconnect_is_in_the_new_history() {
        let hold = Arc::new(Notify::new());
        let mut fake = FakeDiscordApi::guild_fixture();
        fake.hold_send = Some(Arc::clone(&hold));
        let api = Arc::new(fake);
        let (mut adapter, tx, mut rx, _) = connected(Arc::clone(&api)).await;
        adapter
            .handle(
                AdapterCommand::SendText {
                    protocol: ProtocolId::Discord,
                    conversation_id: conversation_id(GUILD, GENERAL),
                    body: "landed".into(),
                    request: 1,
                    reply_to: None,
                },
                &tx,
            )
            .expect("send");
        sends_at_hold(&api, 1).await;
        adapter
            .handle(
                AdapterCommand::Connect {
                    protocol: ProtocolId::Discord,
                },
                &tx,
            )
            .expect("reconnect");
        let _ = inbox_loaded(&mut rx).await;
        hold.notify_waiters();
        let accepted = until(&mut rx, |event| {
            matches!(event, AdapterEvent::MessageReplaced { .. })
        })
        .await;
        let message_id = accepted
            .iter()
            .find_map(|event| match event {
                AdapterEvent::MessageReplaced { message, .. } => Some(message.id.clone()),
                _ => None,
            })
            .expect("replaced row");
        adapter
            .handle(
                AdapterCommand::OpenChat {
                    protocol: ProtocolId::Discord,
                    conversation_id: conversation_id(GUILD, GENERAL),
                },
                &tx,
            )
            .expect("open");
        let opened = until(&mut rx, |event| {
            matches!(event, AdapterEvent::HistoryLoaded { .. })
        })
        .await;
        assert!(
            opened.iter().any(|event| matches!(
                event,
                AdapterEvent::MessagesRemoved { message_ids, .. }
                    if message_ids.contains(&message_id)
            )),
            "the accepted id is not in the new history: {opened:?}"
        );
    }

    /// #174 item 7: one Refused status for a refused token, from start and
    /// from a later connect.
    #[tokio::test]
    async fn a_refused_token_emits_one_refused_status() {
        let vault = Arc::new(MemoryDiscordVault::new());
        vault.set_bot_token("User personal-token");
        let adapter = DiscordAdapter::new(Arc::clone(&vault) as Arc<dyn DiscordSecretVault>);
        let mut host = crate::host::AdapterHost::spawn_adapters(
            &tokio::runtime::Handle::current(),
            vec![Box::new(adapter)],
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
        let started = host.poll_events();
        assert_eq!(refused_statuses(&started), 1, "start: {started:?}");
        assert!(
            started.iter().any(is_unlinked),
            "start unlinks: {started:?}"
        );
        host.send(AdapterCommand::Connect {
            protocol: ProtocolId::Discord,
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        let again = host.poll_events();
        assert_eq!(refused_statuses(&again), 1, "connect: {again:?}");
    }

    fn refused_statuses(events: &[AdapterEvent]) -> usize {
        events
            .iter()
            .filter(|event| {
                matches!(
                    event,
                    AdapterEvent::Status {
                        status: AdapterStatus::Refused,
                        ..
                    }
                )
            })
            .count()
    }

    /// #174 item 10: a late success is dropped once the newer session has ended.
    #[tokio::test]
    async fn a_late_send_after_the_new_session_ends_is_dropped() {
        let hold = Arc::new(Notify::new());
        let mut fake = FakeDiscordApi::guild_fixture();
        fake.hold_send = Some(Arc::clone(&hold));
        let api = Arc::new(fake);
        let (mut adapter, tx, mut rx, _) = connected(Arc::clone(&api)).await;
        adapter
            .handle(
                AdapterCommand::SendText {
                    protocol: ProtocolId::Discord,
                    conversation_id: conversation_id(GUILD, GENERAL),
                    body: "late".into(),
                    request: 1,
                    reply_to: None,
                },
                &tx,
            )
            .expect("send");
        sends_at_hold(&api, 1).await;
        adapter
            .handle(
                AdapterCommand::Connect {
                    protocol: ProtocolId::Discord,
                },
                &tx,
            )
            .expect("reconnect");
        let _ = inbox_loaded(&mut rx).await;
        adapter
            .handle(
                AdapterCommand::Disconnect {
                    protocol: ProtocolId::Discord,
                },
                &tx,
            )
            .expect("disconnect");
        let events = until(&mut rx, is_unlinked).await;
        let rejected = position(&events, |event| {
            matches!(event, AdapterEvent::SendRejected { request: 1, .. })
        })
        .expect("the carried send is rejected");
        let unlinked = position(&events, is_unlinked).expect("unlinked");
        assert!(rejected < unlinked);
        hold.notify_waiters();
        tokio::time::sleep(Duration::from_millis(50)).await;
        let late = drain(&mut rx);
        assert!(
            late.iter().all(|event| !matches!(
                event,
                AdapterEvent::SendAccepted { .. }
                    | AdapterEvent::SendRejected { .. }
                    | AdapterEvent::MessageReplaced { .. }
            )),
            "a late success followed the ended session: {late:?}"
        );
    }

    /// Codex r4138146946: a `SendDone` is already queued when a refused
    /// reconnect emits `Unlinked`. The answer and the row come first.
    #[tokio::test]
    async fn a_queued_send_is_answered_before_a_refused_reconnect() {
        let hold = Arc::new(Notify::new());
        let pause = Arc::new(SendResultPause::default());
        let mut fake = FakeDiscordApi::guild_fixture();
        fake.hold_send = Some(Arc::clone(&hold));
        fake.send_result_pause = Some(Arc::clone(&pause));
        let api = Arc::new(fake);
        let (mut adapter, vault) = fake_adapter(Arc::clone(&api), Some(FIXTURE_TOKEN));
        let (tx, mut rx) = unbounded_channel();
        adapter
            .handle(
                AdapterCommand::Connect {
                    protocol: ProtocolId::Discord,
                },
                &tx,
            )
            .expect("connect");
        let _ = inbox_loaded(&mut rx).await;
        adapter
            .handle(
                AdapterCommand::SendText {
                    protocol: ProtocolId::Discord,
                    conversation_id: conversation_id(GUILD, GENERAL),
                    body: "already out".into(),
                    request: 4,
                    reply_to: None,
                },
                &tx,
            )
            .expect("send");
        sends_at_hold(&api, 1).await;
        let parked = adapter.session.as_ref().expect("session").park().await;
        hold.notify_one();
        tokio::time::timeout(Duration::from_secs(2), pause.arrived.notified())
            .await
            .expect("SendDone is queued");
        vault.set_bot_token("Bearer oauth-fixture");
        adapter
            .handle(
                AdapterCommand::Connect {
                    protocol: ProtocolId::Discord,
                },
                &tx,
            )
            .expect("refused");
        let early = drain(&mut rx);
        assert!(
            !early.iter().any(is_unlinked),
            "Unlinked waits for the queued send: {early:?}"
        );
        assert!(
            early.iter().any(|event| matches!(
                event,
                AdapterEvent::Status {
                    status: AdapterStatus::Refused,
                    ..
                }
            )),
            "the refusal is published: {early:?}"
        );
        parked.release();
        pause.release.notify_waiters();
        let events = until(&mut rx, is_unlinked).await;
        let accepted = position(&events, |event| {
            matches!(event, AdapterEvent::SendAccepted { request: 4, .. })
        })
        .expect("the queued send is accepted");
        let replaced = position(&events, |event| {
            matches!(
                event,
                AdapterEvent::MessageReplaced { message, .. } if message.body == "already out"
            )
        })
        .expect("the row is replaced");
        let unlinked = position(&events, is_unlinked).expect("unlinked");
        assert!(accepted < unlinked && replaced < unlinked);
        tokio::time::sleep(Duration::from_millis(50)).await;
        let late = drain(&mut rx);
        assert!(
            late.iter().all(|event| !matches!(
                event,
                AdapterEvent::SendAccepted { request: 4, .. }
                    | AdapterEvent::SendRejected { request: 4, .. }
                    | AdapterEvent::MessageReplaced { .. }
                    | AdapterEvent::Account {
                        state: AccountState::Unlinked,
                        ..
                    }
            )),
            "nothing for that send follows Unlinked: {late:?}"
        );
    }

    /// Codex r4138146952: a send carried from the previous session is still
    /// in flight at shutdown. It is answered before `Stopped`.
    #[tokio::test]
    async fn a_carried_send_is_answered_before_shutdown() {
        let hold = Arc::new(Notify::new());
        let mut fake = FakeDiscordApi::guild_fixture();
        fake.hold_send = Some(Arc::clone(&hold));
        let api = Arc::new(fake);
        let (mut adapter, tx, mut rx, _) = connected(Arc::clone(&api)).await;
        adapter
            .handle(
                AdapterCommand::SendText {
                    protocol: ProtocolId::Discord,
                    conversation_id: conversation_id(GUILD, GENERAL),
                    body: "carried".into(),
                    request: 1,
                    reply_to: None,
                },
                &tx,
            )
            .expect("send");
        sends_at_hold(&api, 1).await;
        let pending = messages(&drain(&mut rx))
            .into_iter()
            .find(|message| message.delivery == crate::Delivery::Pending)
            .expect("pending row")
            .id
            .clone();
        adapter
            .handle(
                AdapterCommand::Connect {
                    protocol: ProtocolId::Discord,
                },
                &tx,
            )
            .expect("reconnect");
        let _ = inbox_loaded(&mut rx).await;
        adapter.shutdown(&tx);
        let events = until(&mut rx, |event| {
            matches!(event, AdapterEvent::Stopped { .. })
        })
        .await;
        let rejected = position(&events, |event| {
            matches!(event, AdapterEvent::SendRejected { request: 1, .. })
        })
        .expect("the carried send is rejected");
        let removed = position(&events, |event| {
            matches!(
                event,
                AdapterEvent::MessagesRemoved { message_ids, .. }
                    if message_ids.contains(&pending)
            )
        })
        .expect("the optimistic row is removed");
        let stopped = position(&events, |event| {
            matches!(event, AdapterEvent::Stopped { .. })
        })
        .expect("stopped");
        assert!(rejected < stopped && removed < stopped);
        hold.notify_waiters();
        tokio::time::sleep(Duration::from_millis(50)).await;
        let late = drain(&mut rx);
        assert!(
            late.iter().all(|event| !matches!(
                event,
                AdapterEvent::SendAccepted { .. }
                    | AdapterEvent::SendRejected { .. }
                    | AdapterEvent::MessageReplaced { .. }
                    | AdapterEvent::Stopped { .. }
            )),
            "nothing follows Stopped: {late:?}"
        );
    }

    /// Codex r4138146963: the successor disconnects while a predecessor send
    /// is still in flight. Releasing it during the wait accepts it before
    /// `Unlinked`.
    #[tokio::test]
    async fn a_predecessor_result_is_accepted_before_unlinked() {
        let hold = Arc::new(Notify::new());
        let mut fake = FakeDiscordApi::guild_fixture();
        fake.hold_send = Some(Arc::clone(&hold));
        let api = Arc::new(fake);
        let (mut adapter, tx, mut rx, _) = connected(Arc::clone(&api)).await;
        adapter
            .handle(
                AdapterCommand::SendText {
                    protocol: ProtocolId::Discord,
                    conversation_id: conversation_id(GUILD, GENERAL),
                    body: "still out".into(),
                    request: 1,
                    reply_to: None,
                },
                &tx,
            )
            .expect("send");
        sends_at_hold(&api, 1).await;
        adapter
            .handle(
                AdapterCommand::Connect {
                    protocol: ProtocolId::Discord,
                },
                &tx,
            )
            .expect("reconnect");
        let _ = inbox_loaded(&mut rx).await;
        let _ = drain(&mut rx);
        adapter
            .handle(
                AdapterCommand::Disconnect {
                    protocol: ProtocolId::Discord,
                },
                &tx,
            )
            .expect("disconnect");
        tokio::time::sleep(Duration::from_millis(50)).await;
        let early = drain(&mut rx);
        assert!(
            !early.iter().any(is_unlinked),
            "Unlinked waits for the carried send: {early:?}"
        );
        hold.notify_waiters();
        let events = until(&mut rx, is_unlinked).await;
        let accepted = position(&events, |event| {
            matches!(event, AdapterEvent::SendAccepted { request: 1, .. })
        })
        .expect("the predecessor send is accepted");
        let replaced = position(&events, |event| {
            matches!(
                event,
                AdapterEvent::MessageReplaced { message, .. } if message.body == "still out"
            )
        })
        .expect("the row is replaced");
        let unlinked = position(&events, is_unlinked).expect("unlinked");
        assert!(accepted < unlinked && replaced < unlinked);
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, AdapterEvent::SendRejected { request: 1, .. })),
            "the accepted send was rejected: {events:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
        let late = drain(&mut rx);
        assert!(
            late.iter().all(|event| !matches!(
                event,
                AdapterEvent::SendAccepted { .. }
                    | AdapterEvent::SendRejected { .. }
                    | AdapterEvent::MessageReplaced { .. }
            )),
            "nothing for that send follows Unlinked: {late:?}"
        );
    }

    /// Codex r4139277688: the flag check and the gate registration are not one
    /// step. A refused connect closes the idle gate in that gap. The send is
    /// rejected and no row is published.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_send_that_loses_the_register_race_rejects_with_no_row() {
        let pause = Arc::new(RegisterPause::default());
        let mut fake = FakeDiscordApi::guild_fixture();
        fake.register_pause = Some(Arc::clone(&pause));
        let api = Arc::new(fake);
        let (mut adapter, vault) = fake_adapter(Arc::clone(&api), Some(FIXTURE_TOKEN));
        let (tx, mut rx) = unbounded_channel();
        adapter
            .handle(
                AdapterCommand::Connect {
                    protocol: ProtocolId::Discord,
                },
                &tx,
            )
            .expect("connect");
        let _ = inbox_loaded(&mut rx).await;
        let _ = drain(&mut rx);
        adapter
            .handle(
                AdapterCommand::SendText {
                    protocol: ProtocolId::Discord,
                    conversation_id: conversation_id(GUILD, GENERAL),
                    body: "late row".into(),
                    request: 7,
                    reply_to: None,
                },
                &tx,
            )
            .expect("send");
        tokio::time::timeout(Duration::from_secs(2), pause.arrived.notified())
            .await
            .expect("registration is waiting");
        vault.set_bot_token("Bearer oauth-fixture");
        adapter
            .handle(
                AdapterCommand::Connect {
                    protocol: ProtocolId::Discord,
                },
                &tx,
            )
            .expect("refused");
        let early = drain(&mut rx);
        assert!(
            early.iter().any(is_unlinked),
            "the idle account ends while registration waits: {early:?}"
        );
        assert!(
            !early.iter().any(|event| matches!(
                event,
                AdapterEvent::MessageReceived { message } if message.body == "late row"
            )),
            "the row was published before registration: {early:?}"
        );
        pause.release();
        let events = until(&mut rx, |event| match event {
            AdapterEvent::SendRejected { request: 7, .. }
            | AdapterEvent::SendAccepted { request: 7, .. } => true,
            AdapterEvent::MessageReceived { message } => message.body == "late row",
            _ => false,
        })
        .await;
        assert!(
            !events.iter().chain(early.iter()).any(|event| matches!(
                event,
                AdapterEvent::MessageReceived { message } if message.body == "late row"
            )),
            "a row followed Unlinked: {events:?}"
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, AdapterEvent::SendAccepted { request: 7, .. })),
            "the closed account accepted the send: {events:?}"
        );
    }

    /// Codex r4139277699: a refused connect arms a 1 s unlink, then a valid
    /// connect opens a new epoch. The old timer does not unlink that session
    /// or reject its send.
    #[tokio::test]
    async fn a_relink_within_the_settle_wait_keeps_the_new_session() {
        let hold = Arc::new(Notify::new());
        let mut fake = FakeDiscordApi::guild_fixture();
        fake.hold_send = Some(Arc::clone(&hold));
        let api = Arc::new(fake);
        let (mut adapter, vault) = fake_adapter(Arc::clone(&api), Some(FIXTURE_TOKEN));
        let (tx, mut rx) = unbounded_channel();
        adapter
            .handle(
                AdapterCommand::Connect {
                    protocol: ProtocolId::Discord,
                },
                &tx,
            )
            .expect("connect");
        let _ = inbox_loaded(&mut rx).await;
        adapter
            .handle(
                AdapterCommand::SendText {
                    protocol: ProtocolId::Discord,
                    conversation_id: conversation_id(GUILD, GENERAL),
                    body: "still out".into(),
                    request: 1,
                    reply_to: None,
                },
                &tx,
            )
            .expect("send");
        sends_at_hold(&api, 1).await;
        vault.set_bot_token("Bearer oauth-fixture");
        adapter
            .handle(
                AdapterCommand::Connect {
                    protocol: ProtocolId::Discord,
                },
                &tx,
            )
            .expect("refused");
        vault.set_bot_token(FIXTURE_TOKEN);
        adapter
            .handle(
                AdapterCommand::Connect {
                    protocol: ProtocolId::Discord,
                },
                &tx,
            )
            .expect("relink");
        let loaded = inbox_loaded(&mut rx).await;
        let linking = position(&loaded, |event| {
            matches!(
                event,
                AdapterEvent::Account {
                    state: AccountState::Linking,
                    ..
                }
            )
        })
        .expect("the new session links");
        assert!(
            !loaded
                .iter()
                .enumerate()
                .any(|(index, event)| { index > linking && is_unlinked(event) }),
            "Unlinked followed the new Linking: {loaded:?}"
        );
        tokio::time::sleep(Duration::from_millis(1200)).await;
        let settled = drain(&mut rx);
        assert!(
            !settled.iter().any(is_unlinked),
            "the old timer unlinked the new session: {settled:?}"
        );
        adapter
            .handle(
                AdapterCommand::SendText {
                    protocol: ProtocolId::Discord,
                    conversation_id: conversation_id(GUILD, GENERAL),
                    body: "after the relink".into(),
                    request: 2,
                    reply_to: None,
                },
                &tx,
            )
            .expect("send");
        sends_at_hold(&api, 2).await;
        hold.notify_waiters();
        let events = until(&mut rx, |event| {
            matches!(event, AdapterEvent::SendAccepted { request: 2, .. })
        })
        .await;
        assert!(
            !events.iter().any(is_unlinked),
            "Unlinked followed the new send: {events:?}"
        );
    }

    /// Codex r4139277704: shutdown while a retiring owner still holds a send.
    /// `Stopped` waits for that owner. The send's real result comes first.
    /// Nothing follows `Stopped`.
    #[tokio::test]
    async fn shutdown_with_a_retiring_owner_answers_before_stopped() {
        let hold = Arc::new(Notify::new());
        let mut fake = FakeDiscordApi::guild_fixture();
        fake.hold_send = Some(Arc::clone(&hold));
        let api = Arc::new(fake);
        let (mut adapter, vault) = fake_adapter(Arc::clone(&api), Some(FIXTURE_TOKEN));
        let (tx, mut rx) = unbounded_channel();
        adapter
            .handle(
                AdapterCommand::Connect {
                    protocol: ProtocolId::Discord,
                },
                &tx,
            )
            .expect("connect");
        let _ = inbox_loaded(&mut rx).await;
        adapter
            .handle(
                AdapterCommand::SendText {
                    protocol: ProtocolId::Discord,
                    conversation_id: conversation_id(GUILD, GENERAL),
                    body: "closing".into(),
                    request: 1,
                    reply_to: None,
                },
                &tx,
            )
            .expect("send");
        sends_at_hold(&api, 1).await;
        let _ = drain(&mut rx);
        vault.set_bot_token("Bearer oauth-fixture");
        adapter
            .handle(
                AdapterCommand::Connect {
                    protocol: ProtocolId::Discord,
                },
                &tx,
            )
            .expect("refused");
        let _ = drain(&mut rx);
        adapter.shutdown(&tx);
        tokio::time::sleep(Duration::from_millis(80)).await;
        let early = drain(&mut rx);
        assert!(
            early.iter().all(|event| !matches!(
                event,
                AdapterEvent::Stopped { .. }
                    | AdapterEvent::SendAccepted { .. }
                    | AdapterEvent::SendRejected { .. }
                    | AdapterEvent::MessagesRemoved { .. }
                    | AdapterEvent::Account { .. }
            )),
            "shutdown took the no-session path while the send was held: {early:?}"
        );
        hold.notify_waiters();
        let events = until(&mut rx, |event| {
            matches!(event, AdapterEvent::Stopped { .. })
        })
        .await;
        let accepted = position(&events, |event| {
            matches!(event, AdapterEvent::SendAccepted { request: 1, .. })
        })
        .expect("the retiring owner accepts the send");
        let stopped = position(&events, |event| {
            matches!(event, AdapterEvent::Stopped { .. })
        })
        .expect("stopped");
        assert!(accepted < stopped);
        assert!(
            !events.iter().any(is_unlinked),
            "Unlinked replaced Stopped: {events:?}"
        );
        // The retire timer is 1 s. It must not publish after Stopped.
        tokio::time::sleep(Duration::from_millis(1200)).await;
        let late = drain(&mut rx);
        assert!(
            late.iter().all(|event| !matches!(
                event,
                AdapterEvent::SendAccepted { .. }
                    | AdapterEvent::SendRejected { .. }
                    | AdapterEvent::MessageReplaced { .. }
                    | AdapterEvent::MessagesRemoved { .. }
                    | AdapterEvent::Account { .. }
                    | AdapterEvent::Stopped { .. }
            )),
            "nothing follows Stopped: {late:?}"
        );
    }

    /// #165 item 1: a send still in flight at the shutdown limit is rejected
    /// before `Stopped`. The module doc says the close answers that send.
    /// Log lines of this thread while the guard lives. Plain text, no ANSI.
    fn capture_logs() -> (
        std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
        tracing::subscriber::DefaultGuard,
    ) {
        #[derive(Clone)]
        struct Buf(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Buf {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        crate::keep_callsite_interest();
        let bytes = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let writer = Buf(std::sync::Arc::clone(&bytes));
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_max_level(tracing::Level::INFO)
            .with_writer(move || writer.clone())
            .finish();
        let guard = tracing::subscriber::set_default(subscriber);
        fresh_interest();
        (bytes, guard)
    }

    /// Another test thread may register a callsite at the same time as the
    /// capture starts, and cache "no subscriber wants it". Read every
    /// callsite's interest again right before the step that logs.
    fn fresh_interest() {
        tracing::callsite::rebuild_interest_cache();
    }

    fn logged(bytes: &std::sync::Mutex<Vec<u8>>) -> String {
        String::from_utf8_lossy(
            &bytes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
        .into_owned()
    }

    #[tokio::test]
    async fn a_stuck_send_at_shutdown_is_rejected() {
        let (logs, _guard) = capture_logs();
        let hold = Arc::new(Notify::new());
        let mut fake = FakeDiscordApi::guild_fixture();
        fake.hold_send = Some(Arc::clone(&hold));
        let api = Arc::new(fake);
        let (mut adapter, tx, mut rx, _) = connected(Arc::clone(&api)).await;
        adapter.shutdown_limit = Duration::from_millis(100);
        adapter
            .handle(
                AdapterCommand::SendText {
                    protocol: ProtocolId::Discord,
                    conversation_id: conversation_id(GUILD, GENERAL),
                    body: "stuck".into(),
                    request: 1,
                    reply_to: None,
                },
                &tx,
            )
            .expect("send");
        sends_at_hold(&api, 1).await;
        let pending = messages(&drain(&mut rx))
            .into_iter()
            .find(|message| message.delivery == crate::Delivery::Pending)
            .expect("pending row")
            .id
            .clone();
        fresh_interest();
        adapter.shutdown(&tx);
        let events = until(&mut rx, |event| {
            matches!(event, AdapterEvent::Stopped { .. })
        })
        .await;
        let rejected = position(&events, |event| {
            matches!(event, AdapterEvent::SendRejected { request: 1, .. })
        })
        .expect("the stuck send is rejected");
        let removed = position(&events, |event| {
            matches!(
                event,
                AdapterEvent::MessagesRemoved { message_ids, .. }
                    if message_ids.contains(&pending)
            )
        })
        .expect("the optimistic row is removed");
        let stopped = position(&events, |event| {
            matches!(event, AdapterEvent::Stopped { .. })
        })
        .expect("stopped");
        assert!(rejected < stopped && removed < stopped);
        // #238: the abandoned send is logged with its chat id, not its text.
        let log = logged(&logs);
        let line = log
            .lines()
            .find(|line| line.contains("discord send abandoned at shutdown"))
            .unwrap_or_else(|| panic!("no log line: {log}"));
        assert!(line.contains("WARN"), "{line}");
        // The chat id is redacted (crate::LogChatId), never logged in full.
        let id = conversation_id(GUILD, GENERAL);
        assert!(line.contains(&crate::LogChatId(&id).to_string()), "{line}");
        assert!(!log.contains(&id), "never the full chat id: {log}");
        assert!(!log.contains("stuck"), "never the text: {log}");
        hold.notify_waiters();
        tokio::time::sleep(Duration::from_millis(50)).await;
        let late = drain(&mut rx);
        assert!(
            late.iter().all(|event| !matches!(
                event,
                AdapterEvent::SendAccepted { .. }
                    | AdapterEvent::SendRejected { .. }
                    | AdapterEvent::MessageReplaced { .. }
                    | AdapterEvent::Stopped { .. }
            )),
            "the late result was published: {late:?}"
        );
    }

    /// Review of #157: the Discord shutdown bound, the owner margin, and
    /// the slack stay below the app close limit.
    #[test]
    fn the_shutdown_bound_leaves_slack_under_the_app_close_limit() {
        let total = SHUTDOWN_LIMIT + session::CLOSING_MARGIN;
        assert!(total + CLOSE_SLACK <= crate::APP_CLOSE_LIMIT);
        assert!(total < crate::APP_CLOSE_LIMIT);
        assert_eq!(SHUTDOWN_LIMIT, Duration::from_secs(4));
    }

    /// Codex r4130981025 on #157: a shutdown that reaches its limit with a
    /// send still in flight emits `Stopped` once, and the owner publishes
    /// nothing after it.
    #[tokio::test]
    async fn a_late_send_publishes_nothing_after_stopped() {
        let hold = Arc::new(Notify::new());
        let mut fake = FakeDiscordApi::guild_fixture();
        fake.hold_send = Some(Arc::clone(&hold));
        let api = Arc::new(fake);
        let (mut adapter, tx, mut rx, _) = connected(Arc::clone(&api)).await;
        adapter.shutdown_limit = Duration::from_millis(100);
        adapter
            .handle(
                AdapterCommand::SendText {
                    protocol: ProtocolId::Discord,
                    conversation_id: conversation_id(GUILD, GENERAL),
                    body: "stuck".into(),
                    request: 1,
                    reply_to: None,
                },
                &tx,
            )
            .expect("send");
        sends_at_hold(&api, 1).await;
        adapter.shutdown(&tx);
        let _ = until(&mut rx, |event| {
            matches!(event, AdapterEvent::Stopped { .. })
        })
        .await;
        hold.notify_waiters();
        tokio::time::sleep(Duration::from_millis(50)).await;
        let late = drain(&mut rx);
        assert!(
            !late.iter().any(|event| matches!(
                event,
                AdapterEvent::SendAccepted { .. }
                    | AdapterEvent::SendRejected { .. }
                    | AdapterEvent::MessageReplaced { .. }
                    | AdapterEvent::MessagesRemoved { .. }
                    | AdapterEvent::Stopped { .. }
            )),
            "nothing after Stopped: {late:?}"
        );
    }

    #[tokio::test]
    async fn shutdown_waits_for_an_inflight_send_before_stopped() {
        let hold = Arc::new(Notify::new());
        let mut fake = FakeDiscordApi::guild_fixture();
        fake.hold_send = Some(Arc::clone(&hold));
        let (mut adapter, tx, mut rx, _) = connected(Arc::new(fake)).await;
        adapter
            .handle(
                AdapterCommand::SendText {
                    protocol: ProtocolId::Discord,
                    conversation_id: conversation_id(GUILD, GENERAL),
                    body: "on the way".into(),
                    request: 1,
                    reply_to: None,
                },
                &tx,
            )
            .expect("pending");
        tokio::time::sleep(Duration::from_millis(20)).await;
        adapter.shutdown(&tx);
        tokio::time::sleep(Duration::from_millis(40)).await;
        let early = drain(&mut rx);
        assert!(
            !early
                .iter()
                .any(|event| matches!(event, AdapterEvent::Stopped { .. })),
            "Stopped waits until the send settles"
        );
        hold.notify_waiters();
        let events = until(&mut rx, |event| {
            matches!(event, AdapterEvent::Stopped { .. })
        })
        .await;
        let accepted = events
            .iter()
            .position(|event| matches!(event, AdapterEvent::SendAccepted { request: 1, .. }));
        let stopped = events
            .iter()
            .position(|event| matches!(event, AdapterEvent::Stopped { .. }))
            .expect("stopped");
        assert!(accepted.is_some_and(|at| at < stopped));
    }

    #[tokio::test]
    async fn a_revoked_token_on_send_unlinks_the_account() {
        let api = Arc::new(FakeDiscordApi::guild_fixture());
        let (mut adapter, tx, mut rx, _) = connected(Arc::clone(&api)).await;
        api.state().unauthorized = true;
        let id = conversation_id(GUILD, GENERAL);
        adapter
            .handle(
                AdapterCommand::SendText {
                    protocol: ProtocolId::Discord,
                    conversation_id: id,
                    body: "too late".into(),
                    request: 1,
                    reply_to: None,
                },
                &tx,
            )
            .expect("send");
        let events = until(&mut rx, |event| {
            matches!(event, AdapterEvent::Notice { .. })
        })
        .await;
        assert!(events.iter().any(|event| matches!(
            event,
            AdapterEvent::Account {
                state: AccountState::Unlinked,
                ..
            }
        )));
        assert!(
            events
                .iter()
                .any(|event| matches!(event, AdapterEvent::SendRejected { request: 1, .. }))
        );
        assert!(events.iter().any(|event| matches!(
            event,
            AdapterEvent::Notice { text, .. } if text.contains("Replace discord.bot_token")
        )));
        assert!(!events.iter().any(|event| matches!(
            event,
            AdapterEvent::Status {
                status: AdapterStatus::Ready,
                ..
            }
        )));
    }

    #[tokio::test]
    async fn a_send_that_registers_after_the_401_step_is_rejected_before_unlink() {
        let hold = Arc::new(Notify::new());
        let arrived = Arc::new(Notify::new());
        let api = Arc::new(FakeDiscordApi::guild_fixture());
        let (mut adapter, tx, mut rx, _) = connected(Arc::clone(&api)).await;
        api.state().hold_unlink = Some(Arc::clone(&hold));
        api.state().unlink_at_barrier = Some(Arc::clone(&arrived));
        api.state().unauthorized = true;
        let id = conversation_id(GUILD, GENERAL);
        adapter
            .handle(
                AdapterCommand::OpenChat {
                    protocol: ProtocolId::Discord,
                    conversation_id: id.clone(),
                },
                &tx,
            )
            .expect("open");
        tokio::time::timeout(Duration::from_secs(2), arrived.notified())
            .await
            .expect("401 is waiting to unlink");
        adapter
            .handle(
                AdapterCommand::SendText {
                    protocol: ProtocolId::Discord,
                    conversation_id: id,
                    body: "keep me".into(),
                    request: 9,
                    reply_to: None,
                },
                &tx,
            )
            .expect("send");
        hold.notify_one();
        let events = until(&mut rx, |event| {
            matches!(event, AdapterEvent::Notice { .. })
        })
        .await;
        let rejected = events
            .iter()
            .position(|event| matches!(event, AdapterEvent::SendRejected { request: 9, .. }))
            .expect("rejected");
        let unlinked = events
            .iter()
            .position(|event| {
                matches!(
                    event,
                    AdapterEvent::Account {
                        state: AccountState::Unlinked,
                        ..
                    }
                )
            })
            .expect("unlinked");
        assert!(
            rejected < unlinked,
            "SendRejected is queued before Unlinked"
        );
        assert!(
            api.state().sent.is_empty(),
            "a revoked generation does not register the send"
        );
    }

    /// Api strong count once in-flight HTTP tasks have finished.
    async fn stable_api_users(api: &Arc<FakeDiscordApi>) -> usize {
        let mut last = Arc::strong_count(api);
        let mut steady = 0u8;
        for _ in 0..50 {
            tokio::time::sleep(Duration::from_millis(20)).await;
            let now = Arc::strong_count(api);
            if now == last {
                steady += 1;
                if steady == 3 {
                    return now;
                }
            } else {
                last = now;
                steady = 0;
            }
        }
        last
    }

    /// Fails when detached owners keep the API client alive.
    async fn wait_for_api_users(api: &Arc<FakeDiscordApi>, expected: usize) {
        let mut last = 0;
        for _ in 0..50 {
            last = Arc::strong_count(api);
            if last == expected {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("api users {last}, expected {expected}");
    }

    /// Waits until `count` sends are past the token check and at the hold.
    async fn sends_at_hold(api: &FakeDiscordApi, count: usize) {
        for _ in 0..100 {
            if api.sends_at_hold.load(std::sync::atomic::Ordering::SeqCst) == count {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("{count} sends did not reach the hold");
    }

    fn position(events: &[AdapterEvent], test: impl Fn(&AdapterEvent) -> bool) -> Option<usize> {
        events.iter().position(test)
    }

    fn is_unlinked(event: &AdapterEvent) -> bool {
        matches!(
            event,
            AdapterEvent::Account {
                state: AccountState::Unlinked,
                ..
            }
        )
    }

    /// A refused token emits Refused, then `Unlinked`, and starts no session.
    fn assert_refused_unlink(rx: &mut UnboundedReceiver<AdapterEvent>) {
        assert!(matches!(
            rx.try_recv(),
            Ok(AdapterEvent::Status {
                protocol: ProtocolId::Discord,
                status: AdapterStatus::Refused,
                detail,
            }) if detail.contains(USER_TOKEN_REFUSAL)
        ));
        assert!(matches!(
            rx.try_recv(),
            Ok(AdapterEvent::Account {
                protocol: ProtocolId::Discord,
                state: AccountState::Unlinked,
            })
        ));
        assert!(rx.try_recv().is_err(), "refusal does not start a session");
    }

    /// Codex r4109120586 on #135 (#138): a send whose HTTP call succeeds
    /// while the 401 step waits ends as `SendAccepted`, before `Unlinked`.
    /// It went out, so the user must not send it again.
    #[tokio::test]
    async fn a_send_that_goes_out_during_the_401_step_is_accepted() {
        let hold = Arc::new(Notify::new());
        let mut fake = FakeDiscordApi::guild_fixture();
        fake.hold_send = Some(Arc::clone(&hold));
        let api = Arc::new(fake);
        let (mut adapter, tx, mut rx, _) = connected(Arc::clone(&api)).await;
        let id = conversation_id(GUILD, GENERAL);
        adapter
            .handle(
                AdapterCommand::SendText {
                    protocol: ProtocolId::Discord,
                    conversation_id: id.clone(),
                    body: "went out".into(),
                    request: 7,
                    reply_to: None,
                },
                &tx,
            )
            .expect("send");
        sends_at_hold(&api, 1).await;
        api.state().unauthorized = true;
        adapter
            .handle(
                AdapterCommand::OpenChat {
                    protocol: ProtocolId::Discord,
                    conversation_id: id,
                },
                &tx,
            )
            .expect("open");
        // The 401 step has finished the load and waits for the send.
        let _ = until(&mut rx, |event| {
            matches!(event, AdapterEvent::HistoryLoaded { .. })
        })
        .await;
        hold.notify_waiters();
        let events = until(&mut rx, is_unlinked).await;
        let accepted = position(&events, |event| {
            matches!(event, AdapterEvent::SendAccepted { request: 7, .. })
        })
        .expect("the send that went out is accepted");
        assert!(accepted < position(&events, is_unlinked).expect("unlinked"));
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, AdapterEvent::SendRejected { request: 7, .. })),
            "a send that went out is not rejected"
        );
    }

    /// qa Low on #135 (#138): a retry in flight during the 401 step sets its
    /// row back to failed with its `SendRejected`, before `Unlinked`.
    #[tokio::test]
    async fn a_retry_during_the_401_step_fails_its_row_again() {
        let hold = Arc::new(Notify::new());
        let mut fake = FakeDiscordApi::guild_fixture();
        fake.hold_send = Some(Arc::clone(&hold));
        let api = Arc::new(fake);
        let (mut adapter, tx, mut rx, _) = connected(Arc::clone(&api)).await;
        let id = conversation_id(GUILD, GENERAL);
        api.state().send_error = Some(api::DiscordApiError::Rejected);
        adapter
            .handle(
                AdapterCommand::SendText {
                    protocol: ProtocolId::Discord,
                    conversation_id: id.clone(),
                    body: "try again".into(),
                    request: 1,
                    reply_to: None,
                },
                &tx,
            )
            .expect("send");
        sends_at_hold(&api, 1).await;
        hold.notify_one();
        let failed = until(&mut rx, |event| {
            matches!(event, AdapterEvent::SendRejected { request: 1, .. })
        })
        .await;
        let row = messages(&failed)
            .iter()
            .find(|message| message.id.contains(":pending:"))
            .map(|message| message.id.clone())
            .expect("the failed row");
        api.state().send_error = None;
        adapter
            .handle(
                AdapterCommand::ResendMessage {
                    protocol: ProtocolId::Discord,
                    conversation_id: id.clone(),
                    message_id: row.clone(),
                    request: 2,
                },
                &tx,
            )
            .expect("retry");
        sends_at_hold(&api, 1).await;
        api.state().unauthorized = true;
        adapter
            .handle(
                AdapterCommand::OpenChat {
                    protocol: ProtocolId::Discord,
                    conversation_id: id,
                },
                &tx,
            )
            .expect("open");
        let events = until(&mut rx, is_unlinked).await;
        let failed_again = position(&events, |event| {
            matches!(
                event,
                AdapterEvent::MessageDelivery { message_id, delivery: crate::Delivery::Failed, .. }
                    if *message_id == row
            )
        })
        .expect("the retried row is failed again");
        let rejected = position(&events, |event| {
            matches!(event, AdapterEvent::SendRejected { request: 2, .. })
        })
        .expect("the retry is rejected");
        let unlinked = position(&events, is_unlinked).expect("unlinked");
        assert!(failed_again < rejected && rejected < unlinked);
        hold.notify_waiters();
    }

    /// Codex r4108983123: a 401 settles a send in flight. When a reconnect
    /// comes during the seal, the optimistic row does not stay pending: the
    /// 401 step removes it with the send's one `SendRejected`.
    #[tokio::test]
    async fn a_401_removes_the_optimistic_row_before_a_reconnect() {
        let hold = Arc::new(Notify::new());
        let seal = Arc::new(Notify::new());
        let arrived = Arc::new(Notify::new());
        let mut fake = FakeDiscordApi::guild_fixture();
        fake.hold_send = Some(Arc::clone(&hold));
        let api = Arc::new(fake);
        let (mut adapter, tx, mut rx, _) = connected(Arc::clone(&api)).await;
        let id = conversation_id(GUILD, GENERAL);
        adapter
            .handle(
                AdapterCommand::SendText {
                    protocol: ProtocolId::Discord,
                    conversation_id: id.clone(),
                    body: "keep me".into(),
                    request: 7,
                    reply_to: None,
                },
                &tx,
            )
            .expect("send");
        let sent = until(&mut rx, |event| {
            matches!(event, AdapterEvent::MessageReceived { .. })
        })
        .await;
        let pending_id = messages(&sent)
            .iter()
            .find(|message| message.id.contains(":pending:"))
            .map(|message| message.id.clone())
            .expect("pending row");
        // The send is past the token check and waits for Discord's answer.
        for _ in 0..50 {
            if api.sends_at_hold.load(std::sync::atomic::Ordering::SeqCst) == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            api.sends_at_hold.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the send is in flight"
        );
        api.state().hold_unlink = Some(Arc::clone(&seal));
        api.state().unlink_at_barrier = Some(Arc::clone(&arrived));
        api.state().unauthorized = true;
        adapter
            .handle(
                AdapterCommand::OpenChat {
                    protocol: ProtocolId::Discord,
                    conversation_id: id.clone(),
                },
                &tx,
            )
            .expect("open");
        tokio::time::timeout(Duration::from_secs(2), arrived.notified())
            .await
            .expect("401 is waiting to unlink");
        let settled = drain(&mut rx);
        let removed = settled
            .iter()
            .position(|event| matches!(
                event,
                AdapterEvent::MessagesRemoved { message_ids, .. } if message_ids.contains(&pending_id)
            ))
            .expect("the optimistic row is removed in the 401 step");
        let rejected = settled
            .iter()
            .position(|event| matches!(event, AdapterEvent::SendRejected { request: 7, .. }))
            .expect("the send is rejected in the 401 step");
        assert!(removed < rejected);

        // A reconnect wins the seal. The row is already settled.
        api.state().unauthorized = false;
        api.state().hold_unlink = None;
        adapter
            .handle(
                AdapterCommand::Connect {
                    protocol: ProtocolId::Discord,
                },
                &tx,
            )
            .expect("reconnect");
        let _ = until(&mut rx, |event| {
            matches!(
                event,
                AdapterEvent::Account {
                    state: AccountState::Linked,
                    ..
                }
            )
        })
        .await;
        seal.notify_one();
        hold.notify_waiters();
        tokio::time::sleep(Duration::from_millis(50)).await;
        let late = drain(&mut rx);
        assert!(
            !late.iter().any(|event| matches!(
                event,
                AdapterEvent::SendAccepted { request: 7, .. }
                    | AdapterEvent::SendRejected { request: 7, .. }
                    | AdapterEvent::MessageReplaced { .. }
            )),
            "the send has one result, and its row is not replaced later"
        );
    }

    #[tokio::test]
    async fn a_paused_401_does_not_unlink_the_session_that_replaced_it() {
        let hold = Arc::new(Notify::new());
        let arrived = Arc::new(Notify::new());
        let api = Arc::new(FakeDiscordApi::guild_fixture());
        let (mut adapter, tx, mut rx, _) = connected(Arc::clone(&api)).await;
        api.state().hold_unlink = Some(Arc::clone(&hold));
        api.state().unlink_at_barrier = Some(Arc::clone(&arrived));
        api.state().unauthorized = true;
        let id = conversation_id(GUILD, GENERAL);
        adapter
            .handle(
                AdapterCommand::OpenChat {
                    protocol: ProtocolId::Discord,
                    conversation_id: id.clone(),
                },
                &tx,
            )
            .expect("open");
        tokio::time::timeout(Duration::from_secs(2), arrived.notified())
            .await
            .expect("401 is waiting to unlink");
        api.state().unauthorized = false;
        api.state().hold_unlink = None;
        adapter
            .handle(
                AdapterCommand::Connect {
                    protocol: ProtocolId::Discord,
                },
                &tx,
            )
            .expect("reconnect");
        let _ = until(&mut rx, |event| {
            matches!(
                event,
                AdapterEvent::Account {
                    state: AccountState::Linked,
                    ..
                }
            )
        })
        .await;
        let _ = drain(&mut rx);
        hold.notify_one();
        tokio::time::sleep(Duration::from_millis(50)).await;
        let late = drain(&mut rx);
        assert!(
            !late.iter().any(|event| {
                matches!(
                    event,
                    AdapterEvent::Account {
                        state: AccountState::Unlinked,
                        ..
                    }
                )
            }),
            "session 1's paused 401 does not unlink session 2"
        );
        adapter
            .handle(
                AdapterCommand::OpenChat {
                    protocol: ProtocolId::Discord,
                    conversation_id: id.clone(),
                },
                &tx,
            )
            .expect("session 2 stays linked");
        let opened = until(&mut rx, |event| {
            matches!(
                event,
                AdapterEvent::HistoryLoaded { conversation_id, .. } if conversation_id == &id
            )
        })
        .await;
        assert!(
            !opened.iter().any(|event| {
                matches!(
                    event,
                    AdapterEvent::Account {
                        state: AccountState::Unlinked,
                        ..
                    }
                )
            }),
            "session 2's generation was not bumped by the stale 401"
        );
    }

    #[tokio::test]
    async fn a_load_during_a_401_seal_still_unlinks() {
        let hold = Arc::new(Notify::new());
        let arrived = Arc::new(Notify::new());
        let api = Arc::new(FakeDiscordApi::guild_fixture());
        let (mut adapter, tx, mut rx, _) = connected(Arc::clone(&api)).await;
        api.state().hold_unlink = Some(Arc::clone(&hold));
        api.state().unlink_at_barrier = Some(Arc::clone(&arrived));
        api.state().unauthorized = true;
        let id = conversation_id(GUILD, GENERAL);
        adapter
            .handle(
                AdapterCommand::OpenChat {
                    protocol: ProtocolId::Discord,
                    conversation_id: id.clone(),
                },
                &tx,
            )
            .expect("open");
        tokio::time::timeout(Duration::from_secs(2), arrived.notified())
            .await
            .expect("401 is waiting to unlink");
        let _ = drain(&mut rx);
        adapter
            .handle(
                AdapterCommand::LoadChats {
                    protocol: ProtocolId::Discord,
                },
                &tx,
            )
            .expect("load while unlink is pending");
        adapter
            .handle(
                AdapterCommand::OpenChat {
                    protocol: ProtocolId::Discord,
                    conversation_id: id.clone(),
                },
                &tx,
            )
            .expect("open while unlink is pending");
        adapter.view_chat(Some(&id), &tx);
        settled(&adapter).await;
        let during = drain(&mut rx);
        assert!(
            during.iter().any(|event| matches!(
                event,
                AdapterEvent::CommandFailed {
                    conversation_id: None,
                    ..
                }
            )),
            "LoadChats is answered as revoked"
        );
        assert!(
            during.iter().any(|event| matches!(
                event,
                AdapterEvent::CommandFailed {
                    conversation_id: Some(chat),
                    ..
                } if chat == &id
            )),
            "OpenChat is answered as revoked"
        );
        assert!(
            !during.iter().any(|event| matches!(
                event,
                AdapterEvent::Account {
                    state: AccountState::Unlinked,
                    ..
                }
            )),
            "ordinary commands leave the pending unlink in place"
        );
        hold.notify_one();
        let events = until(&mut rx, |event| {
            matches!(
                event,
                AdapterEvent::Account {
                    state: AccountState::Unlinked,
                    ..
                }
            )
        })
        .await;
        assert!(
            events.iter().any(|event| matches!(
                event,
                AdapterEvent::Account {
                    state: AccountState::Unlinked,
                    ..
                }
            )),
            "the pending unlink still arrives"
        );
    }

    #[tokio::test]
    async fn read_only_and_unknown_channels_refuse_send() {
        let api = Arc::new(FakeDiscordApi::guild_fixture());
        let (mut adapter, tx, mut rx, _) = connected(Arc::clone(&api)).await;
        for id in [
            conversation_id(GUILD, NEWS),
            conversation_id(GUILD, SECRET),
            // Looks like a DM channel id. It is not in the guild list.
            "discord:0:777".to_string(),
        ] {
            adapter
                .handle(
                    AdapterCommand::SendText {
                        protocol: ProtocolId::Discord,
                        conversation_id: id,
                        body: "nope".into(),
                        request: 0,
                        reply_to: None,
                    },
                    &tx,
                )
                .expect("refusal is a note");
        }
        adapter
            .handle(
                AdapterCommand::OpenChat {
                    protocol: ProtocolId::Discord,
                    conversation_id: conversation_id(GUILD, SECRET),
                },
                &tx,
            )
            .expect("unknown channel is a note");
        settled(&adapter).await;
        let events = drain(&mut rx);
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, AdapterEvent::SendRejected { .. }))
                .count(),
            3,
            "each refused send names itself so the draft can stay"
        );
        assert!(events.iter().any(|event| matches!(
            event,
            AdapterEvent::Notice { text, .. } if text.contains("Send Messages")
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            AdapterEvent::Notice { text, .. } if text.contains("Direct messages are out of scope")
        )));
        assert!(!events.iter().any(|event| matches!(
            event,
            AdapterEvent::Status {
                status: AdapterStatus::Refused,
                ..
            }
        )));
        assert!(api.state().sent.is_empty());
    }

    #[tokio::test]
    async fn an_older_channel_list_does_not_overwrite_a_newer_one() {
        let hold = Arc::new(Notify::new());
        let api = Arc::new(FakeDiscordApi::guild_fixture());
        let (mut adapter, tx, mut rx, _) = connected(Arc::clone(&api)).await;
        api.state().hold_channels = Some(Arc::clone(&hold));
        adapter
            .handle(
                AdapterCommand::LoadChats {
                    protocol: ProtocolId::Discord,
                },
                &tx,
            )
            .expect("slow reload");
        tokio::time::sleep(Duration::from_millis(30)).await;
        api.state()
            .channels
            .get_mut(&GUILD)
            .expect("guild")
            .retain(|channel| channel.id != NEWS);
        api.state().hold_channels = None;
        adapter
            .handle(
                AdapterCommand::LoadChats {
                    protocol: ProtocolId::Discord,
                },
                &tx,
            )
            .expect("fast reload");
        let events = inbox_loaded(&mut rx).await;
        assert!(events.iter().any(|event| matches!(
            event,
            AdapterEvent::ConversationRemoved { id, .. } if *id == conversation_id(GUILD, NEWS)
        )));
        hold.notify_waiters();
        tokio::time::sleep(Duration::from_millis(50)).await;
        let late = drain(&mut rx);
        assert!(
            !conversations(&late)
                .iter()
                .any(|row| row.id == conversation_id(GUILD, NEWS)),
            "the slower list must not put the channel back"
        );
    }

    #[tokio::test]
    async fn an_older_reload_ticket_does_not_emit_command_failed() {
        let hold = Arc::new(Notify::new());
        let arrived = Arc::new(Notify::new());
        let api = Arc::new(FakeDiscordApi::guild_fixture());
        let (mut adapter, tx, mut rx, _) = connected(Arc::clone(&api)).await;
        api.state().hold_load = Some(Arc::clone(&hold));
        api.state().hold_load_arrived = Some(Arc::clone(&arrived));
        adapter
            .handle(
                AdapterCommand::LoadChats {
                    protocol: ProtocolId::Discord,
                },
                &tx,
            )
            .expect("slow reload");
        tokio::time::timeout(Duration::from_secs(2), arrived.notified())
            .await
            .expect("older reload is in flight");
        api.state().hold_load = None;
        adapter
            .handle(
                AdapterCommand::LoadChats {
                    protocol: ProtocolId::Discord,
                },
                &tx,
            )
            .expect("newer reload");
        let _ = inbox_loaded(&mut rx).await;
        api.state().next_error = Some(api::DiscordApiError::Transport);
        hold.notify_one();
        tokio::time::sleep(Duration::from_millis(50)).await;
        let late = drain(&mut rx);
        assert!(
            !late.iter().any(|event| {
                matches!(
                    event,
                    AdapterEvent::CommandFailed { .. }
                        | AdapterEvent::Status {
                            status: AdapterStatus::Error,
                            ..
                        }
                        | AdapterEvent::Account {
                            state: AccountState::Unlinked,
                            ..
                        }
                )
            }),
            "an older reload ticket emits nothing after a newer list"
        );
    }

    #[tokio::test]
    async fn a_revoked_session_drops_a_channel_list_that_finishes_later() {
        let hold = Arc::new(Notify::new());
        let arrived = Arc::new(Notify::new());
        let api = Arc::new(FakeDiscordApi::guild_fixture());
        let (mut adapter, tx, mut rx, _) = connected(Arc::clone(&api)).await;
        api.state().hold_channels = Some(Arc::clone(&hold));
        api.state().channels_at_barrier = Some(Arc::clone(&arrived));
        adapter
            .handle(
                AdapterCommand::LoadChats {
                    protocol: ProtocolId::Discord,
                },
                &tx,
            )
            .expect("reload");
        tokio::time::timeout(Duration::from_secs(2), arrived.notified())
            .await
            .expect("reload reached the channel list");
        api.state().unauthorized = true;
        let id = conversation_id(GUILD, GENERAL);
        adapter
            .handle(
                AdapterCommand::OpenChat {
                    protocol: ProtocolId::Discord,
                    conversation_id: id,
                },
                &tx,
            )
            .expect("open");
        let _ = until(&mut rx, |event| {
            matches!(event, AdapterEvent::Notice { .. })
        })
        .await;
        hold.notify_waiters();
        tokio::time::sleep(Duration::from_millis(50)).await;
        let late = drain(&mut rx);
        assert!(
            !late.iter().any(|event| {
                matches!(
                    event,
                    AdapterEvent::Account {
                        state: AccountState::Linked,
                        ..
                    } | AdapterEvent::ConversationUpsert { .. }
                        | AdapterEvent::ChatListLoaded { .. }
                )
            }),
            "a revoked session does not publish the channel list"
        );
    }

    #[tokio::test]
    async fn an_old_reload_401_does_not_unlink_the_new_session() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let hold = Arc::new(Notify::new());
        let arrived = Arc::new(Notify::new());
        let preview_release = Arc::new(AtomicBool::new(true));
        let mut fake = FakeDiscordApi::guild_fixture();
        fake.hold_preview = Some(Arc::clone(&preview_release));
        let api = Arc::new(fake);
        let (mut adapter, tx, mut rx, _) = connected(Arc::clone(&api)).await;
        let previews_before = api.preview_calls.load(Ordering::SeqCst);
        // Session 2's previews wait here so the global 401 hits only the old reload.
        preview_release.store(false, Ordering::SeqCst);
        api.state().hold_load = Some(Arc::clone(&hold));
        api.state().hold_load_arrived = Some(Arc::clone(&arrived));
        adapter
            .handle(
                AdapterCommand::LoadChats {
                    protocol: ProtocolId::Discord,
                },
                &tx,
            )
            .expect("reload");
        tokio::time::timeout(Duration::from_secs(2), arrived.notified())
            .await
            .expect("reload reached the bot user");
        // The first session is already inside the hold. The replacement must not wait there.
        api.state().hold_load = None;
        adapter
            .handle(
                AdapterCommand::Connect {
                    protocol: ProtocolId::Discord,
                },
                &tx,
            )
            .expect("reconnect");
        let _ = until(&mut rx, |event| {
            matches!(
                event,
                AdapterEvent::Account {
                    state: AccountState::Linked,
                    ..
                }
            )
        })
        .await;
        let _ = drain(&mut rx);
        for _ in 0..400 {
            if api.preview_calls.load(Ordering::SeqCst) >= previews_before + 2 {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(
            api.preview_calls.load(Ordering::SeqCst) >= previews_before + 2,
            "session 2's previews are past the token check and waiting"
        );
        api.state().unauthorized = true;
        hold.notify_one();
        tokio::time::sleep(Duration::from_millis(50)).await;
        let late = drain(&mut rx);
        assert!(
            !late.iter().any(|event| {
                matches!(
                    event,
                    AdapterEvent::Account {
                        state: AccountState::Unlinked,
                        ..
                    }
                )
            }),
            "session 1's 401 does not unlink session 2"
        );
        api.state().unauthorized = false;
        preview_release.store(true, Ordering::SeqCst);
        let id = conversation_id(GUILD, GENERAL);
        adapter
            .handle(
                AdapterCommand::OpenChat {
                    protocol: ProtocolId::Discord,
                    conversation_id: id.clone(),
                },
                &tx,
            )
            .expect("session 2 stays linked");
        let opened = until(&mut rx, |event| {
            matches!(
                event,
                AdapterEvent::HistoryLoaded { conversation_id, .. } if conversation_id == &id
            )
        })
        .await;
        assert!(
            !opened.iter().any(|event| {
                matches!(
                    event,
                    AdapterEvent::Account {
                        state: AccountState::Unlinked,
                        ..
                    }
                )
            }),
            "session 2 stays linked after the old reload fails"
        );
    }

    #[tokio::test]
    async fn reload_removes_channels_that_left_the_list() {
        let api = Arc::new(FakeDiscordApi::guild_fixture());
        let (mut adapter, tx, mut rx, _) = connected(Arc::clone(&api)).await;
        api.state()
            .channels
            .get_mut(&GUILD)
            .expect("guild")
            .retain(|channel| channel.id != NEWS);
        adapter
            .handle(
                AdapterCommand::LoadChats {
                    protocol: ProtocolId::Discord,
                },
                &tx,
            )
            .expect("reload");
        let events = inbox_loaded(&mut rx).await;
        assert!(events.iter().any(|event| matches!(
            event,
            AdapterEvent::ConversationRemoved { id, .. } if *id == conversation_id(GUILD, NEWS)
        )));
        assert_eq!(conversations(&events).len(), 1);
        let ready_at = events.iter().position(is_ready).expect("ready");
        let row_at = events
            .iter()
            .position(|event| matches!(event, AdapterEvent::ConversationUpsert { .. }))
            .expect("remaining channel");
        assert!(ready_at < row_at);
    }

    #[tokio::test]
    async fn reconnect_blocks_open_until_the_bot_id_returns() {
        let api = Arc::new(FakeDiscordApi::guild_fixture());
        let (mut adapter, tx, mut rx, _) = connected(Arc::clone(&api)).await;
        let hold = Arc::new(Notify::new());
        api.state().hold_load = Some(Arc::clone(&hold));
        adapter
            .handle(
                AdapterCommand::Connect {
                    protocol: ProtocolId::Discord,
                },
                &tx,
            )
            .expect("reconnect");
        tokio::time::sleep(Duration::from_millis(20)).await;
        let opened = adapter.handle(
            AdapterCommand::OpenChat {
                protocol: ProtocolId::Discord,
                conversation_id: conversation_id(GUILD, GENERAL),
            },
            &tx,
        );
        assert!(matches!(
            opened,
            Err(AdapterError::Unavailable { reason, .. }) if reason.contains("still loading")
        ));
        let events = drain(&mut rx);
        assert!(messages(&events).is_empty());
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, AdapterEvent::Notice { .. }))
        );
        hold.notify_waiters();
    }

    #[tokio::test]
    async fn reconnect_drops_rows_the_new_page_no_longer_has() {
        let api = Arc::new(FakeDiscordApi::guild_fixture());
        let (mut adapter, tx, mut rx, _) = connected(Arc::clone(&api)).await;
        let id = conversation_id(GUILD, GENERAL);
        adapter
            .handle(
                AdapterCommand::OpenChat {
                    protocol: ProtocolId::Discord,
                    conversation_id: id.clone(),
                },
                &tx,
            )
            .expect("open");
        let _ = until(&mut rx, |event| {
            matches!(event, AdapterEvent::HistoryLoaded { .. })
        })
        .await;
        adapter
            .handle(
                AdapterCommand::SendText {
                    protocol: ProtocolId::Discord,
                    conversation_id: id.clone(),
                    body: "posted".into(),
                    request: 1,
                    reply_to: None,
                },
                &tx,
            )
            .expect("send");
        let sent = until(&mut rx, |event| {
            matches!(event, AdapterEvent::MessageReplaced { .. })
        })
        .await;
        let sent_id = sent
            .iter()
            .find_map(|event| match event {
                AdapterEvent::MessageReplaced { message, .. } => Some(message.id.clone()),
                _ => None,
            })
            .expect("sent id");
        adapter
            .handle(
                AdapterCommand::Connect {
                    protocol: ProtocolId::Discord,
                },
                &tx,
            )
            .expect("reconnect");
        let _ = inbox_loaded(&mut rx).await;
        api.state()
            .history
            .get_mut(&GENERAL)
            .expect("history")
            .retain(|message| message.id != 1);
        adapter
            .handle(
                AdapterCommand::OpenChat {
                    protocol: ProtocolId::Discord,
                    conversation_id: id,
                },
                &tx,
            )
            .expect("reopen");
        let events = until(&mut rx, |event| {
            matches!(event, AdapterEvent::HistoryLoaded { .. })
        })
        .await;
        let removed: Vec<&str> = events
            .iter()
            .filter_map(|event| match event {
                AdapterEvent::MessagesRemoved { message_ids, .. } => {
                    Some(message_ids.iter().map(String::as_str))
                }
                _ => None,
            })
            .flatten()
            .collect();
        assert!(removed.contains(&"discord:1"), "aged-out history row");
        assert!(
            removed.iter().any(|row| *row == sent_id),
            "a sent row is part of the page the next load replaces"
        );
    }

    #[tokio::test]
    async fn connect_removes_channels_that_left_the_list() {
        let api = Arc::new(FakeDiscordApi::guild_fixture());
        let (mut adapter, tx, mut rx, _) = connected(Arc::clone(&api)).await;
        api.state()
            .channels
            .get_mut(&GUILD)
            .expect("guild")
            .retain(|channel| channel.id != NEWS);
        adapter
            .handle(
                AdapterCommand::Connect {
                    protocol: ProtocolId::Discord,
                },
                &tx,
            )
            .expect("reconnect");
        let events = inbox_loaded(&mut rx).await;
        assert!(events.iter().any(|event| matches!(
            event,
            AdapterEvent::ConversationRemoved { id, .. } if *id == conversation_id(GUILD, NEWS)
        )));
        assert_eq!(conversations(&events).len(), 1);
    }

    /// Channel list fails with `error`. No conversations. The token stays out of the detail.
    async fn channel_list_fails(error: api::DiscordApiError, fragment: &str) {
        let api = Arc::new(FakeDiscordApi::guild_fixture());
        api.state().next_error = Some(error);
        let (mut adapter, _vault) = fake_adapter(api, Some(FIXTURE_TOKEN));
        let (tx, mut rx) = unbounded_channel();
        adapter.start(tx);
        let events = until(&mut rx, |event| {
            matches!(
                event,
                AdapterEvent::Status {
                    status: AdapterStatus::Error,
                    ..
                }
            )
        })
        .await;
        assert!(conversations(&events).is_empty());
        assert!(!format!("{events:?}").contains(FIXTURE_TOKEN));
        let Some(AdapterEvent::Status { status, detail, .. }) = events.last() else {
            panic!("error status");
        };
        assert_eq!(*status, AdapterStatus::Error);
        assert!(detail.contains("did not load"));
        assert!(detail.contains(fragment));
        assert!(!DiscordAdapter::inbox_account_linked(*status, detail));
    }

    #[tokio::test]
    async fn network_error_stops_the_channel_list() {
        channel_list_fails(api::DiscordApiError::Transport, "network error").await;
    }

    #[tokio::test]
    async fn rate_limit_stops_the_channel_list() {
        channel_list_fails(
            api::DiscordApiError::RateLimited {
                retry_after: Duration::ZERO,
            },
            "rate limit",
        )
        .await;
    }

    #[tokio::test]
    async fn revoked_token_stops_a_later_channel_list() {
        let api = Arc::new(FakeDiscordApi::guild_fixture());
        let (mut adapter, tx, mut rx, events) = connected(Arc::clone(&api)).await;
        assert_eq!(conversations(&events).len(), 2);
        api.state().unauthorized = true;
        adapter
            .handle(
                AdapterCommand::LoadChats {
                    protocol: ProtocolId::Discord,
                },
                &tx,
            )
            .expect("reload");
        let events = until(&mut rx, |event| {
            matches!(
                event,
                AdapterEvent::Status {
                    status: AdapterStatus::Error,
                    ..
                }
            )
        })
        .await;
        assert!(conversations(&events).is_empty());
        assert!(!format!("{events:?}").contains(FIXTURE_TOKEN));
        let Some(AdapterEvent::Status { status, detail, .. }) = events.last() else {
            panic!("error status");
        };
        assert!(detail.contains("did not load"));
        assert!(detail.contains("Replace discord.bot_token"));
        assert!(!DiscordAdapter::inbox_account_linked(*status, detail));
    }

    #[tokio::test]
    async fn rejected_token_reports_an_error_without_conversations() {
        let api = Arc::new(FakeDiscordApi::guild_fixture());
        api.state().unauthorized = true;
        let (mut adapter, _vault) = fake_adapter(api, Some(FIXTURE_TOKEN));
        let (tx, mut rx) = unbounded_channel();
        adapter.start(tx);
        let events = until(&mut rx, |event| {
            matches!(
                event,
                AdapterEvent::Status {
                    status: AdapterStatus::Error,
                    ..
                }
            )
        })
        .await;
        assert!(conversations(&events).is_empty());
        let Some(AdapterEvent::Status { status, detail, .. }) = events.last() else {
            panic!("error status");
        };
        assert!(detail.contains("Replace discord.bot_token"));
        assert!(!detail.contains(FIXTURE_TOKEN));
        assert!(!DiscordAdapter::inbox_account_linked(*status, detail));
    }

    #[tokio::test]
    async fn a_replaced_history_load_still_finishes() {
        let hold = Arc::new(Notify::new());
        let mut fake = FakeDiscordApi::guild_fixture();
        fake.hold_history = Some(Arc::clone(&hold));
        let (mut adapter, tx, mut rx, _) = connected(Arc::new(fake)).await;
        let id = conversation_id(GUILD, GENERAL);
        adapter
            .handle(
                AdapterCommand::OpenChat {
                    protocol: ProtocolId::Discord,
                    conversation_id: id.clone(),
                },
                &tx,
            )
            .expect("open");
        tokio::time::sleep(Duration::from_millis(20)).await;
        adapter
            .handle(
                AdapterCommand::Connect {
                    protocol: ProtocolId::Discord,
                },
                &tx,
            )
            .expect("reconnect");
        hold.notify_waiters();
        let linked = inbox_loaded(&mut rx).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        let rest = drain(&mut rx);
        assert!(
            linked.iter().chain(rest.iter()).all(|event| !matches!(
                event,
                AdapterEvent::HistoryLoaded { conversation_id, .. } if conversation_id == &id
            )),
            "a replaced load does not end the new session's history: {linked:?} {rest:?}"
        );
        assert!(
            messages(&linked).is_empty() && messages(&rest).is_empty(),
            "a replaced load does not publish rows"
        );
    }

    /// An inbox event that would link or fill the shell after `Unlinked`.
    fn repopulates(event: &AdapterEvent) -> bool {
        matches!(
            event,
            AdapterEvent::Account {
                state: AccountState::Linked,
                ..
            } | AdapterEvent::ConversationUpsert { .. }
                | AdapterEvent::ConversationRemoved { .. }
                | AdapterEvent::ChatListLoaded { .. }
                | AdapterEvent::MessageReceived { .. }
                | AdapterEvent::MessagesRemoved { .. }
                | AdapterEvent::HistoryLoaded { .. }
                | AdapterEvent::Status {
                    status: AdapterStatus::Ready,
                    ..
                }
        )
    }

    /// Codex r4131954091 on #157: disconnect retires the owner before
    /// `Unlinked`. A channel-list result already queued must not publish
    /// `Linked` or conversations after that.
    ///
    /// `current_thread` keeps the resumed notify and the owner's `ReloadDone`
    /// in one poll, so the result is queued before disconnect runs.
    #[tokio::test(flavor = "current_thread")]
    async fn a_queued_channel_list_publishes_nothing_after_unlinked() {
        let hold = Arc::new(Notify::new());
        let arrived = Arc::new(Notify::new());
        let resumed = Arc::new(Notify::new());
        let api = Arc::new(FakeDiscordApi::guild_fixture());
        let (mut adapter, tx, mut rx, _) = connected(Arc::clone(&api)).await;
        let _ = drain(&mut rx);
        api.state().hold_channels = Some(Arc::clone(&hold));
        api.state().channels_at_barrier = Some(Arc::clone(&arrived));
        api.state().channels_resumed = Some(Arc::clone(&resumed));
        adapter
            .handle(
                AdapterCommand::LoadChats {
                    protocol: ProtocolId::Discord,
                },
                &tx,
            )
            .expect("reload");
        tokio::time::timeout(Duration::from_secs(2), arrived.notified())
            .await
            .expect("list is in flight");
        let parked = adapter.session.as_ref().expect("session").park().await;
        hold.notify_one();
        tokio::time::timeout(Duration::from_secs(2), resumed.notified())
            .await
            .expect("list result is queued");
        adapter
            .handle(
                AdapterCommand::Disconnect {
                    protocol: ProtocolId::Discord,
                },
                &tx,
            )
            .expect("disconnect");
        parked.release();
        tokio::time::sleep(Duration::from_millis(50)).await;
        let events = drain(&mut rx);
        let unlinked = events.iter().position(is_unlinked).expect("unlinked");
        assert!(
            events[unlinked + 1..]
                .iter()
                .all(|event| !repopulates(event)),
            "queued list published after Unlinked: {:?}",
            &events[unlinked + 1..]
        );
    }

    /// Codex r4131954091 on #157: a history result already queued when
    /// disconnect retires the owner must not publish rows after `Unlinked`.
    #[tokio::test(flavor = "current_thread")]
    async fn a_queued_history_publishes_nothing_after_unlinked() {
        let hold = Arc::new(Notify::new());
        let arrived = Arc::new(Notify::new());
        let resumed = Arc::new(Notify::new());
        let mut fake = FakeDiscordApi::guild_fixture();
        fake.hold_history = Some(Arc::clone(&hold));
        fake.history_at_hold = Some(Arc::clone(&arrived));
        fake.history_resumed = Some(Arc::clone(&resumed));
        let (mut adapter, tx, mut rx, _) = connected(Arc::new(fake)).await;
        let _ = drain(&mut rx);
        adapter
            .handle(
                AdapterCommand::OpenChat {
                    protocol: ProtocolId::Discord,
                    conversation_id: conversation_id(GUILD, GENERAL),
                },
                &tx,
            )
            .expect("open");
        tokio::time::timeout(Duration::from_secs(2), arrived.notified())
            .await
            .expect("history is in flight");
        let parked = adapter.session.as_ref().expect("session").park().await;
        hold.notify_one();
        tokio::time::timeout(Duration::from_secs(2), resumed.notified())
            .await
            .expect("history result is queued");
        adapter
            .handle(
                AdapterCommand::Disconnect {
                    protocol: ProtocolId::Discord,
                },
                &tx,
            )
            .expect("disconnect");
        parked.release();
        tokio::time::sleep(Duration::from_millis(50)).await;
        let events = drain(&mut rx);
        let unlinked = events.iter().position(is_unlinked).expect("unlinked");
        assert!(
            events[unlinked + 1..]
                .iter()
                .all(|event| !repopulates(event)),
            "queued history published after Unlinked: {:?}",
            &events[unlinked + 1..]
        );
    }

    /// An unlink ends the session as a disconnect does, and it removes the
    /// bot token from the vault. The flush event lets the shell remove it
    /// from the keychain. The next connect finds no token.
    #[tokio::test]
    async fn unlink_removes_the_bot_token_and_ends_the_session() {
        let (mut adapter, vault) = fake_adapter(
            Arc::new(FakeDiscordApi::guild_fixture()),
            Some(FIXTURE_TOKEN),
        );
        let (tx, mut rx) = unbounded_channel();
        adapter
            .handle(
                AdapterCommand::ConnectDiscord {
                    mode: DiscordAuthMode::Bot,
                },
                &tx,
            )
            .expect("connect");
        inbox_loaded(&mut rx).await;
        adapter
            .handle(
                AdapterCommand::Unlink {
                    protocol: ProtocolId::Discord,
                },
                &tx,
            )
            .expect("unlink");
        assert_eq!(vault.bot_token(), None);
        let events = until(&mut rx, is_unlinked).await;
        assert!(events.contains(&AdapterEvent::FlushSecrets), "{events:?}");
        assert!(
            events.iter().any(|event| matches!(
                event,
                AdapterEvent::Status {
                    status: AdapterStatus::Stubbed,
                    detail,
                    ..
                } if detail == UNLINKED_DETAIL
            )),
            "{events:?}"
        );
        for event in &events {
            assert!(!format!("{event:?}").contains(FIXTURE_TOKEN));
        }
        adapter
            .handle(
                AdapterCommand::Connect {
                    protocol: ProtocolId::Discord,
                },
                &tx,
            )
            .expect("connect with no token");
        tokio::time::sleep(Duration::from_millis(50)).await;
        let events = drain(&mut rx);
        assert!(
            events.iter().any(|event| matches!(
                event,
                AdapterEvent::Status { detail, .. } if detail.contains(BOT_TOKEN_MISSING)
            )),
            "{events:?}"
        );
        assert!(!events.iter().any(is_ready));
    }

    #[tokio::test]
    async fn disconnect_drops_history_from_the_old_session() {
        let hold = Arc::new(Notify::new());
        let mut fake = FakeDiscordApi::guild_fixture();
        fake.hold_history = Some(Arc::clone(&hold));
        let (mut adapter, tx, mut rx, _) = connected(Arc::new(fake)).await;
        adapter
            .handle(
                AdapterCommand::OpenChat {
                    protocol: ProtocolId::Discord,
                    conversation_id: conversation_id(GUILD, GENERAL),
                },
                &tx,
            )
            .expect("open");
        adapter
            .handle(
                AdapterCommand::Disconnect {
                    protocol: ProtocolId::Discord,
                },
                &tx,
            )
            .expect("disconnect");
        hold.notify_one();
        tokio::time::sleep(Duration::from_millis(50)).await;
        let events = drain(&mut rx);
        assert!(messages(&events).is_empty());
        assert!(matches!(
            adapter.handle(
                AdapterCommand::OpenChat {
                    protocol: ProtocolId::Discord,
                    conversation_id: conversation_id(GUILD, GENERAL),
                },
                &tx
            ),
            Err(AdapterError::Unavailable { .. })
        ));
    }

    #[tokio::test]
    async fn connect_after_hydrate_loads_channels_that_start_missed() {
        let (mut adapter, vault) = fake_adapter(Arc::new(FakeDiscordApi::guild_fixture()), None);
        let (tx, mut rx) = unbounded_channel();
        adapter.start(tx.clone());
        assert!(drain(&mut rx).iter().any(|event| matches!(
            event,
            AdapterEvent::Status { detail, .. } if detail.contains(BOT_TOKEN_MISSING)
        )));
        vault.set_bot_token(FIXTURE_TOKEN);
        adapter
            .handle(
                AdapterCommand::Connect {
                    protocol: ProtocolId::Discord,
                },
                &tx,
            )
            .expect("reconnect");
        let events = inbox_loaded(&mut rx).await;
        assert_eq!(conversations(&events).len(), 2);
        let rendered = format!("{events:?} {adapter:?}");
        assert!(!rendered.contains(FIXTURE_TOKEN));
    }

    #[test]
    fn missing_token_detail_does_not_mark_the_account_linked() {
        assert!(
            !BOT_TOKEN_MISSING.contains(BOT_TOKEN_PRESENT),
            "the missing-token sentence must not satisfy the armed check"
        );
        let missing = format!("Discord bot inbox. {BOT_TOKEN_MISSING}.");
        assert!(!DiscordAdapter::inbox_account_linked(
            AdapterStatus::Stubbed,
            &missing
        ));
        let armed = format!("Discord bot inbox. {BOT_TOKEN_PRESENT}.");
        assert_eq!(
            DiscordAdapter::inbox_account_linked(AdapterStatus::Ready, &armed),
            DiscordAdapter::bot_inbox_compiled()
        );
        assert!(!DiscordAdapter::inbox_account_linked(
            AdapterStatus::Refused,
            &armed
        ));
    }

    #[test]
    fn unverified_bearer_in_the_vault_refuses_and_unlinks() {
        let vault = Arc::new(MemoryDiscordVault::new());
        vault.set_bot_token("Bearer oauth-fixture");
        let mut adapter = DiscordAdapter::new(Arc::clone(&vault) as Arc<dyn DiscordSecretVault>);
        let (tx, mut rx) = unbounded_channel();
        adapter
            .handle(
                AdapterCommand::ConnectDiscord {
                    mode: DiscordAuthMode::OAuth,
                },
                &tx,
            )
            .expect("a refused token emits its status and returns");
        assert_refused_unlink(&mut rx);
        let rendered = format!("{adapter:?}");
        assert!(!rendered.contains("oauth-fixture"));
        assert!(!rendered.to_ascii_lowercase().contains("bearer oauth"));
    }

    #[test]
    fn user_token_in_the_vault_refuses_and_unlinks() {
        let vault = Arc::new(MemoryDiscordVault::new());
        vault.set_bot_token("User personal-token");
        let mut adapter = DiscordAdapter::new(Arc::clone(&vault) as Arc<dyn DiscordSecretVault>);
        let (tx, mut rx) = unbounded_channel();
        adapter
            .handle(
                AdapterCommand::ConnectDiscord {
                    mode: DiscordAuthMode::Bot,
                },
                &tx,
            )
            .expect("a refused token emits its status and returns");
        assert_refused_unlink(&mut rx);
        let rendered = format!("{adapter:?}");
        assert!(!rendered.contains("personal-token"));
    }

    #[test]
    fn user_account_self_bot_path_is_refused() {
        let err = DiscordAdapter::connect_user_account().unwrap_err();
        assert!(matches!(
            err,
            AdapterError::Refused {
                protocol: ProtocolId::Discord,
                ..
            }
        ));

        let mut adapter = DiscordAdapter::memory();
        let (tx, mut rx) = unbounded_channel();
        let err = adapter
            .handle(
                AdapterCommand::ConnectDiscord {
                    mode: DiscordAuthMode::UserAccount,
                },
                &tx,
            )
            .unwrap_err();
        assert!(matches!(
            err,
            AdapterError::Refused {
                protocol: ProtocolId::Discord,
                ..
            }
        ));
        assert!(matches!(
            rx.try_recv(),
            Ok(AdapterEvent::Account {
                protocol: ProtocolId::Discord,
                state: AccountState::Unlinked,
            })
        ));
        assert!(rx.try_recv().is_err(), "refusal does not start a session");
    }

    #[test]
    fn sources_do_not_automate_a_user_account() {
        for src in [
            include_str!("mod.rs"),
            include_str!("api.rs"),
            include_str!("inbox.rs"),
            include_str!("session.rs"),
            include_str!("twilight.rs"),
        ] {
            assert!(!src.contains(concat!("Token::", "User")));
            assert!(!src.contains(concat!("self", "bot")));
            assert!(!src.contains(concat!("/users/", "@me")));
            assert!(!src.contains(concat!("seren", "ity")));
            assert!(!src.contains(concat!("private_", "channels")));
            assert!(!src.contains(concat!("create_", "private_channel")));
        }
        let toml = include_str!("../../Cargo.toml");
        assert!(toml.contains("discord-bot"));
        assert!(toml.contains("default = []"));
        assert!(!toml.contains(concat!("seren", "ity")));
        // ADR 0013: a release ships the bot inbox, and the release-features
        // job tests it. The default test script stays feature-off.
        let tests = include_str!("../../../../scripts/test.sh");
        let zips = include_str!("../../../../.github/workflows/os-zips.yml");
        assert!(!tests.contains("discord-bot"));
        assert!(zips.contains("discord-bot"));
        let lock = include_str!("../../../../Cargo.lock");
        assert!(!lock.contains(concat!("seren", "ity")));
        assert!(lock.contains("name = \"twilight-http\""));
    }

    /// Refresh ends with `ChatListLoaded`, so the shell stops the chat-list
    /// spinner (contract kit finding, ADR 0010 rule 9).
    #[tokio::test]
    async fn refresh_ends_with_chat_list_loaded() {
        let (mut adapter, tx, mut rx, _) =
            connected(Arc::new(FakeDiscordApi::guild_fixture())).await;
        adapter
            .handle(
                AdapterCommand::LoadChats {
                    protocol: ProtocolId::Discord,
                },
                &tx,
            )
            .expect("refresh");
        until(&mut rx, |event| {
            matches!(
                event,
                AdapterEvent::ChatListLoaded {
                    protocol: ProtocolId::Discord
                }
            )
        })
        .await;
    }

    /// The bot inbox follows the adapter contract of the shell (ADR 0010).
    #[tokio::test]
    async fn the_bot_inbox_follows_the_adapter_contract() {
        let (adapter, _vault) = fake_adapter(
            Arc::new(FakeDiscordApi::guild_fixture()),
            Some(FIXTURE_TOKEN),
        );
        // The test build compiles the inbox without feature `discord-bot`,
        // so check against the capabilities of the feature build.
        let mut kit = crate::contract::Contract::new(Box::new(adapter)).with_capabilities(
            ProtocolCapabilities {
                sends_text: true,
                ..CAPABILITIES
            },
        );
        kit.send(AdapterCommand::ConnectDiscord {
            mode: DiscordAuthMode::Bot,
        });
        kit.linked().await;
        kit.check_loads_after_reconnect(AdapterCommand::Connect {
            protocol: ProtocolId::Discord,
        })
        .await;
        kit.run_all().await;
    }
}
