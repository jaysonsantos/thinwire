//! Telegram adapter on the official TDLib path (`tdlib-rs`).
//!
//! Default builds keep a compile-safe auth state machine so CI does not need
//! system TDLib. Enable `telegram-tdlib` to compile the live client. Read
//! credentials from [`TelegramSecretVault`] — never put them on commands, never
//! log them, never commit them.

mod auth_error;
#[cfg(feature = "telegram-tdlib")]
mod call_map;
#[cfg_attr(not(feature = "telegram-tdlib"), allow(dead_code))]
mod calls;
mod credentials;
mod data_dir;
mod db_key;
mod engine;
mod inbox;
mod lifecycle;
mod router;
mod status_text;

#[cfg(feature = "telegram-tdlib")]
mod media_map;
#[cfg(feature = "telegram-tdlib")]
mod members;
#[cfg(feature = "telegram-tdlib")]
mod presence;
#[cfg(feature = "telegram-tdlib")]
mod search;
#[cfg(feature = "telegram-tdlib")]
mod tdlib;

use std::fmt;
use std::sync::Arc;

use tokio::sync::mpsc::UnboundedSender;

use engine::TelegramAuthEngine;

pub use calls::{TELEGRAM_CALLS_HELPER_PROGRAM, TelegramCalls};
pub use credentials::{
    TelegramApiOrigin, TelegramApiSource, resolve_telegram_api, telegram_api_available,
};
pub use data_dir::has_database as telegram_database_exists;
pub use inbox::parse_telegram_chat_id;
pub use status_text::{
    TELEGRAM_CHATS_NOT_LOADED, TELEGRAM_MESSAGES_NOT_LOADED, TELEGRAM_NOT_MARKED_READ,
    telegram_failure_shown_elsewhere,
};

#[cfg(test)]
use super::adapter::TelegramCodeVia;
use super::adapter::{
    AdapterCommand, AdapterError, AdapterEvent, AdapterStatus, EventTx, ForwardTopic, MessageTopic,
    ProtocolAdapter, ProtocolCapabilities, ProtocolId, SupportClass, TelegramAuthPhase,
    TelegramAuthStep, emit_flush_secrets, emit_older_history_loaded, emit_send_rejected,
    emit_status,
};
use super::secrets::TelegramSecretVault;

#[cfg(feature = "telegram-tdlib")]
const CAPABILITY_DETAIL: &str =
    "Official TDLib via Rust bindings (tdlib-rs). Supported goal. Live client compiled.";

#[cfg(not(feature = "telegram-tdlib"))]
const CAPABILITY_DETAIL: &str = "Official TDLib via Rust bindings (tdlib-rs). Supported goal. TDLib unavailable in this build; enable feature telegram-tdlib after a local TDLib install.";

/// The status line after the user unlinked the account.
const UNLINKED_DETAIL: &str = "Telegram is unlinked. This computer is logged out.";

const CAPABILITIES: ProtocolCapabilities = ProtocolCapabilities {
    id: ProtocolId::Telegram,
    support: SupportClass::Supported,
    short_label: "Supported · official Telegram app",
    detail: CAPABILITY_DETAIL,
    official_api: true,
    allows_user_account_automation: false,
    sends_text: true,
    pages_history: true,
    sends_media: true,
    message_actions: crate::MessageActions::ALL,
    typing: true,
    mentions: true,
    finds_mentions: true,
    message_search: true,
    mark_read: true,
    calls: false,
    adapter_call_sound: false,
    voice_calls_only: false,
};

/// Official Telegram path. Default builds report TDLib unavailable.
pub struct TelegramAdapter {
    secrets: Arc<dyn TelegramSecretVault>,
    api_source: TelegramApiSource,
    engine: TelegramAuthEngine,
    /// The parts of a call (ADR 0020). `None`: this app cannot call.
    calls: Option<TelegramCalls>,
    /// Host login epoch. A step sent under an older value is ignored.
    login_epoch: super::adapter::LoginEpoch,
    #[cfg(feature = "telegram-tdlib")]
    tdlib: tdlib::TdlibRuntime,
}

impl TelegramAdapter {
    #[must_use]
    pub fn new(secrets: Arc<dyn TelegramSecretVault>) -> Self {
        Self::with_source(secrets, TelegramApiSource::from_build())
    }

    #[must_use]
    pub fn with_source(
        secrets: Arc<dyn TelegramSecretVault>,
        api_source: TelegramApiSource,
    ) -> Self {
        Self::with_login_epoch(secrets, api_source, std::sync::Arc::default())
    }

    /// The host's adapter: it shares the host's login epoch, so a step queued
    /// before Cancel is ignored, and login events of that client are dropped.
    #[must_use]
    pub(crate) fn with_login_epoch(
        secrets: Arc<dyn TelegramSecretVault>,
        api_source: TelegramApiSource,
        login_epoch: super::adapter::LoginEpoch,
    ) -> Self {
        Self {
            secrets,
            api_source,
            engine: TelegramAuthEngine::new(),
            calls: None,
            login_epoch: std::sync::Arc::clone(&login_epoch),
            #[cfg(feature = "telegram-tdlib")]
            tdlib: tdlib::TdlibRuntime::with_login_epoch(login_epoch),
        }
    }

    /// Make and take calls with the call helper (ADR 0020).
    #[must_use]
    pub(crate) fn with_calls(mut self, calls: Option<TelegramCalls>) -> Self {
        #[cfg(feature = "telegram-tdlib")]
        self.tdlib.set_calls(calls.clone());
        self.calls = calls;
        self
    }

    /// Test helper that owns a process-local vault.
    #[must_use]
    pub fn memory() -> Self {
        Self::new(Arc::new(super::secrets::MemorySecretVault::new()))
    }

    #[must_use]
    pub const fn capabilities() -> ProtocolCapabilities {
        CAPABILITIES
    }

    /// True when the `telegram-tdlib` feature compiled the live client.
    #[must_use]
    pub const fn uses_tdlib_hook() -> bool {
        uses_tdlib_hook()
    }

    #[must_use]
    pub fn backend_detail() -> &'static str {
        if uses_tdlib_hook() {
            "tdlib-rs live client compiled; FFI and network I/O stay off the UI thread"
        } else {
            "TDLib unavailable — enable feature telegram-tdlib after a local TDLib install; never put api_id/api_hash in the repo"
        }
    }

    /// The user unlinked this account. The session marker goes first, so
    /// the next start does not resume. With TDLib, the worker then logs out:
    /// Telegram ends the session and TDLib deletes its local data. The
    /// database key stays for the next login. The next login step starts a
    /// new client, with no app restart.
    fn unlink(&mut self, events: &EventTx) {
        self.engine.reset();
        self.secrets
            .set_secret(super::secrets::TelegramSecretKey::Session, "");
        request_secret_flush(events);
        #[cfg(feature = "telegram-tdlib")]
        self.tdlib.log_out();
        super::adapter::emit_account(
            events,
            ProtocolId::Telegram,
            super::adapter::AccountState::Unlinked,
        );
        emit_status(
            events,
            ProtocolId::Telegram,
            AdapterStatus::Stubbed,
            UNLINKED_DETAIL,
        );
    }

    fn handle_auth(
        &mut self,
        step: TelegramAuthStep,
        epoch: u64,
        events: &EventTx,
    ) -> Result<(), AdapterError> {
        // Cancel bumps the epoch and clears the secrets before this command
        // is dequeued. Running it would emit an unstamped `Failed` (the phone
        // or code is already gone) onto the cancelled screen or the next login.
        if epoch != self.login_epoch.load(std::sync::atomic::Ordering::SeqCst) {
            return Ok(());
        }
        let phase = match self
            .engine
            .submit(step, self.secrets.as_ref(), &self.api_source)
        {
            Ok(phase) => phase,
            Err(error) => {
                // Cancel can clear the phone or code between the check above
                // and here. Stamp the failure with the step's epoch: the host
                // drops it at delivery if Cancel moved the epoch (PR #49 review).
                let _ = events.send(AdapterEvent::Login {
                    epoch,
                    event: Box::new(AdapterEvent::TelegramAuth {
                        phase: TelegramAuthPhase::Failed,
                    }),
                });
                return Err(error);
            }
        };
        #[cfg(feature = "telegram-tdlib")]
        {
            self.tdlib.submit(
                step,
                Arc::clone(&self.secrets),
                self.api_source.clone(),
                events,
            );
            let _ = phase;
            Ok(())
        }
        #[cfg(not(feature = "telegram-tdlib"))]
        {
            let _ = events.send(AdapterEvent::Login {
                epoch,
                event: Box::new(AdapterEvent::TelegramAuth { phase }),
            });
            emit_status(
                events,
                ProtocolId::Telegram,
                phase_status(phase),
                phase_detail(phase, Self::backend_detail()),
            );
            Ok(())
        }
    }
}

impl Default for TelegramAdapter {
    fn default() -> Self {
        Self::memory()
    }
}

impl fmt::Debug for TelegramAdapter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TelegramAdapter")
            .field("tdlib", &uses_tdlib_hook())
            .field("api_source", &self.api_source)
            .field("last_phase", &self.engine.last_phase())
            .finish()
    }
}

impl ProtocolAdapter for TelegramAdapter {
    fn id(&self) -> ProtocolId {
        ProtocolId::Telegram
    }

    fn capabilities(&self) -> ProtocolCapabilities {
        let calls = uses_tdlib_hook() && self.calls.as_ref().is_some_and(TelegramCalls::installed);
        ProtocolCapabilities {
            calls,
            adapter_call_sound: calls,
            voice_calls_only: calls
                && !self.calls.as_ref().is_some_and(TelegramCalls::has_pictures),
            ..CAPABILITIES
        }
    }

    fn start(&mut self, events: EventTx) {
        tracing::info!(backend = Self::backend_detail(), "telegram adapter start");
        emit_status(
            &events,
            ProtocolId::Telegram,
            if uses_tdlib_hook() {
                AdapterStatus::Connecting
            } else {
                AdapterStatus::Stubbed
            },
            Self::backend_detail(),
        );
    }

    /// Close every TDLib client, then `Stopped` (no TDLib: `Stopped` at once).
    fn shutdown(&mut self, events: &EventTx) {
        self.engine.reset();
        #[cfg(feature = "telegram-tdlib")]
        self.tdlib.shutdown(events);
        #[cfg(not(feature = "telegram-tdlib"))]
        super::adapter::emit_stopped(events, ProtocolId::Telegram);
    }

    /// `ViewChat` owns the chat live messages are marked read in.
    /// History load does not. No worker yet means there is no open chat.
    fn view_chat(&mut self, conversation_id: Option<&str>, _events: &EventTx) {
        #[cfg(feature = "telegram-tdlib")]
        self.tdlib.view_chat(conversation_id.map(str::to_owned));
        #[cfg(not(feature = "telegram-tdlib"))]
        let _ = conversation_id;
    }

    /// `ViewTopic` owns the topic live messages are marked read in.
    fn view_topic(&mut self, conversation_id: &str, topic: MessageTopic, _events: &EventTx) {
        #[cfg(feature = "telegram-tdlib")]
        self.tdlib.view_topic(conversation_id.to_owned(), topic);
        #[cfg(not(feature = "telegram-tdlib"))]
        let _ = (conversation_id, topic);
    }

    fn handle(&mut self, command: AdapterCommand, events: &EventTx) -> Result<(), AdapterError> {
        match command {
            AdapterCommand::TelegramAuth { step, epoch } => self.handle_auth(step, epoch, events),
            AdapterCommand::Connect {
                protocol: ProtocolId::Telegram,
            } => {
                emit_status(
                    events,
                    ProtocolId::Telegram,
                    if uses_tdlib_hook() {
                        AdapterStatus::Connecting
                    } else {
                        AdapterStatus::Stubbed
                    },
                    Self::backend_detail(),
                );
                Ok(())
            }
            AdapterCommand::Disconnect {
                protocol: ProtocolId::Telegram,
            } => {
                self.engine.reset();
                #[cfg(feature = "telegram-tdlib")]
                self.tdlib.stop();
                emit_status(
                    events,
                    ProtocolId::Telegram,
                    AdapterStatus::Stubbed,
                    "Telegram disconnected.",
                );
                Ok(())
            }
            AdapterCommand::Unlink {
                protocol: ProtocolId::Telegram,
            } => {
                self.unlink(events);
                Ok(())
            }
            AdapterCommand::LoadChats {
                protocol: ProtocolId::Telegram,
            } => self.dispatch_live(events, LiveCall::LoadChats),
            AdapterCommand::OpenChat {
                protocol: ProtocolId::Telegram,
                conversation_id,
            } => {
                if parse_telegram_chat_id(&conversation_id).is_none() {
                    return Err(AdapterError::Unavailable {
                        protocol: ProtocolId::Telegram,
                        reason: "chat id is not a Telegram chat",
                    });
                }
                self.dispatch_live(events, LiveCall::OpenChat(conversation_id))
            }
            AdapterCommand::LoadOlderMessages {
                protocol: ProtocolId::Telegram,
                conversation_id,
                before_message_id,
                store_cursor: _,
            } => {
                let owned = inbox::parse_message_id(&before_message_id)
                    .is_some_and(|(chat_id, _)| inbox::conversation_id(chat_id) == conversation_id);
                let result = if owned {
                    self.dispatch_live(
                        events,
                        LiveCall::LoadOlder {
                            conversation_id: conversation_id.clone(),
                            before_message_id: before_message_id.clone(),
                        },
                    )
                } else {
                    Err(AdapterError::Unavailable {
                        protocol: ProtocolId::Telegram,
                        reason: "message id is not in this Telegram chat",
                    })
                };
                // A refused request ends too, so the UI stops its spinner and
                // does not ask again in this state.
                if result.is_err() {
                    emit_older_history_loaded(
                        events,
                        ProtocolId::Telegram,
                        conversation_id,
                        before_message_id,
                        false,
                        None,
                        None,
                    );
                }
                result
            }
            AdapterCommand::ResendMessage {
                protocol: ProtocolId::Telegram,
                conversation_id,
                message_id,
                request,
            } => {
                let owned = inbox::parse_message_id(&message_id)
                    .is_some_and(|(chat_id, _)| inbox::conversation_id(chat_id) == conversation_id);
                let result = if owned {
                    self.dispatch_live(
                        events,
                        LiveCall::Resend {
                            conversation_id: conversation_id.clone(),
                            message_id,
                            request,
                        },
                    )
                } else {
                    Err(AdapterError::Unavailable {
                        protocol: ProtocolId::Telegram,
                        reason: "message id is not in this Telegram chat",
                    })
                };
                // Name this retry in the rejection, so the UI ends only it.
                if result.is_err() {
                    emit_send_rejected(events, ProtocolId::Telegram, conversation_id, request);
                }
                result
            }
            AdapterCommand::SendText {
                protocol: ProtocolId::Telegram,
                conversation_id,
                body,
                request,
                reply_to,
            } => {
                let rejected = if body.trim().is_empty() {
                    Some("message text is empty")
                } else if parse_telegram_chat_id(&conversation_id).is_none() {
                    Some("chat id is not a Telegram chat")
                } else {
                    None
                };
                let result = match rejected {
                    Some(reason) => Err(AdapterError::Unavailable {
                        protocol: ProtocolId::Telegram,
                        reason,
                    }),
                    None => self.dispatch_live(
                        events,
                        LiveCall::SendText {
                            conversation_id: conversation_id.clone(),
                            body,
                            request,
                            reply_to,
                        },
                    ),
                };
                // Name this send in the rejection, so the UI fails only it.
                if result.is_err() {
                    emit_send_rejected(events, ProtocolId::Telegram, conversation_id, request);
                }
                result
            }
            AdapterCommand::OpenTopic {
                protocol: ProtocolId::Telegram,
                conversation_id,
                topic,
            } => {
                if parse_telegram_chat_id(&conversation_id).is_none() {
                    return Err(AdapterError::Unavailable {
                        protocol: ProtocolId::Telegram,
                        reason: "chat id is not a Telegram chat",
                    });
                }
                self.dispatch_live(
                    events,
                    LiveCall::OpenTopic {
                        conversation_id,
                        topic,
                    },
                )
            }
            AdapterCommand::LoadOlderTopic {
                protocol: ProtocolId::Telegram,
                conversation_id,
                topic,
                before_message_id,
            } => {
                let owned = inbox::parse_message_id(&before_message_id)
                    .is_some_and(|(chat_id, _)| inbox::conversation_id(chat_id) == conversation_id);
                let result = if owned {
                    self.dispatch_live(
                        events,
                        LiveCall::LoadOlderTopic {
                            conversation_id: conversation_id.clone(),
                            topic,
                            before_message_id: before_message_id.clone(),
                        },
                    )
                } else {
                    Err(AdapterError::Unavailable {
                        protocol: ProtocolId::Telegram,
                        reason: "message id is not in this Telegram chat",
                    })
                };
                if result.is_err() {
                    emit_older_history_loaded(
                        events,
                        ProtocolId::Telegram,
                        conversation_id,
                        before_message_id,
                        false,
                        None,
                        Some(topic),
                    );
                }
                result
            }
            AdapterCommand::SendTopicText {
                protocol: ProtocolId::Telegram,
                conversation_id,
                topic,
                body,
                request,
                reply_to,
            } => {
                let rejected = if body.trim().is_empty() {
                    Some("message text is empty")
                } else if parse_telegram_chat_id(&conversation_id).is_none() {
                    Some("chat id is not a Telegram chat")
                } else {
                    None
                };
                let result = match rejected {
                    Some(reason) => Err(AdapterError::Unavailable {
                        protocol: ProtocolId::Telegram,
                        reason,
                    }),
                    None => self.dispatch_live(
                        events,
                        LiveCall::SendTopicText {
                            conversation_id: conversation_id.clone(),
                            topic,
                            body,
                            request,
                            reply_to,
                        },
                    ),
                };
                if result.is_err() {
                    emit_send_rejected(events, ProtocolId::Telegram, conversation_id, request);
                }
                result
            }
            AdapterCommand::DownloadFile {
                protocol: ProtocolId::Telegram,
                file_id,
                secret,
            } => self.dispatch_live(events, LiveCall::DownloadFile { file_id, secret }),
            AdapterCommand::DownloadVoice {
                protocol: ProtocolId::Telegram,
                file_id,
            } => self.dispatch_live(events, LiveCall::DownloadVoice { file_id }),
            AdapterCommand::DownloadVideo {
                protocol: ProtocolId::Telegram,
                file_id,
            } => self.dispatch_live(events, LiveCall::DownloadVideo { file_id }),
            AdapterCommand::DownloadDocument {
                protocol: ProtocolId::Telegram,
                file_id,
            } => self.dispatch_live(events, LiveCall::DownloadDocument { file_id }),
            AdapterCommand::DeleteMessage {
                protocol: ProtocolId::Telegram,
                conversation_id,
                message_id,
                for_everyone,
            } => self.dispatch_live(
                events,
                LiveCall::DeleteMessage {
                    conversation_id,
                    message_id,
                    for_everyone,
                },
            ),
            AdapterCommand::React {
                protocol: ProtocolId::Telegram,
                conversation_id,
                message_id,
                emoji,
                add,
            } => self.dispatch_live(
                events,
                LiveCall::React {
                    conversation_id,
                    message_id,
                    emoji,
                    add,
                },
            ),
            AdapterCommand::EditMessage {
                protocol: ProtocolId::Telegram,
                conversation_id,
                message_id,
                body,
            } => self.dispatch_live(
                events,
                LiveCall::EditMessage {
                    conversation_id,
                    message_id,
                    body,
                },
            ),
            AdapterCommand::ForwardMessages {
                protocol: ProtocolId::Telegram,
                from_conversation_id,
                message_ids,
                to_conversation_id,
                to_topic,
            } => self.dispatch_live(
                events,
                LiveCall::ForwardMessages {
                    from_conversation_id,
                    message_ids,
                    to_conversation_id,
                    to_topic,
                },
            ),
            AdapterCommand::SetTyping {
                protocol: ProtocolId::Telegram,
                conversation_id,
                topic,
                typing,
            } => self.dispatch_live(
                events,
                LiveCall::SetTyping {
                    conversation_id,
                    topic,
                    typing,
                },
            ),
            AdapterCommand::LoadMembers {
                protocol: ProtocolId::Telegram,
                conversation_id,
            } => self.dispatch_live(events, LiveCall::LoadMembers { conversation_id }),
            AdapterCommand::StartCall {
                protocol: ProtocolId::Telegram,
                conversation_id,
                video,
            } => self.dispatch_live(
                events,
                LiveCall::Call(calls::CallAction::Start {
                    conversation_id,
                    video,
                }),
            ),
            AdapterCommand::AnswerCall {
                protocol: ProtocolId::Telegram,
                call,
                video,
            } => self.dispatch_live(
                events,
                LiveCall::Call(calls::CallAction::Answer { call, video }),
            ),
            AdapterCommand::SetCallCamera {
                protocol: ProtocolId::Telegram,
                call,
                on,
            } => self.dispatch_live(
                events,
                LiveCall::Call(calls::CallAction::Camera { call, on }),
            ),
            AdapterCommand::EndCall {
                protocol: ProtocolId::Telegram,
                call,
            } => self.dispatch_live(events, LiveCall::Call(calls::CallAction::End { call })),
            AdapterCommand::SetCallMuted {
                protocol: ProtocolId::Telegram,
                call,
                muted,
            } => self.dispatch_live(
                events,
                LiveCall::Call(calls::CallAction::Mute { call, muted }),
            ),
            AdapterCommand::SetCallSound {
                protocol: ProtocolId::Telegram,
                sound,
            } => self.dispatch_live(events, LiveCall::Call(calls::CallAction::Sound(sound))),
            AdapterCommand::MarkRead {
                protocol: ProtocolId::Telegram,
                conversation_id,
            } => self.dispatch_live(events, LiveCall::MarkRead { conversation_id }),
            AdapterCommand::PressButton {
                protocol: ProtocolId::Telegram,
                conversation_id,
                message_id,
                data,
            } => self.dispatch_live(
                events,
                LiveCall::PressButton {
                    conversation_id,
                    message_id,
                    data,
                },
            ),
            AdapterCommand::SearchMessages {
                protocol: ProtocolId::Telegram,
                conversation_id,
                query,
                request,
            } => self.dispatch_live(
                events,
                LiveCall::SearchMessages {
                    conversation_id,
                    query,
                    request,
                },
            ),
            AdapterCommand::SendMedia {
                protocol: ProtocolId::Telegram,
                conversation_id,
                topic,
                files,
                caption,
                request,
            } => {
                let rejected = if files.is_empty() {
                    Some("no photo or video to send")
                } else if parse_telegram_chat_id(&conversation_id).is_none() {
                    Some("chat id is not a Telegram chat")
                } else {
                    None
                };
                let result = match rejected {
                    Some(reason) => Err(AdapterError::Unavailable {
                        protocol: ProtocolId::Telegram,
                        reason,
                    }),
                    None => self.dispatch_live(
                        events,
                        LiveCall::SendMedia {
                            conversation_id: conversation_id.clone(),
                            topic,
                            files,
                            caption,
                            request,
                        },
                    ),
                };
                if result.is_err() {
                    emit_send_rejected(events, ProtocolId::Telegram, conversation_id, request);
                }
                result
            }
            other => Err(AdapterError::Unavailable {
                protocol: ProtocolId::Telegram,
                reason: command_mismatch(other),
            }),
        }
    }
}

#[must_use]
pub const fn uses_tdlib_hook() -> bool {
    cfg!(feature = "telegram-tdlib")
}

fn command_mismatch(_command: AdapterCommand) -> &'static str {
    "command is not handled by the Telegram adapter"
}

#[cfg(not(feature = "telegram-tdlib"))]
const fn phase_status(phase: TelegramAuthPhase) -> AdapterStatus {
    match phase {
        TelegramAuthPhase::Ready => AdapterStatus::Ready,
        TelegramAuthPhase::Unavailable => AdapterStatus::Stubbed,
        TelegramAuthPhase::Failed => AdapterStatus::Error,
        TelegramAuthPhase::NeedPhone
        | TelegramAuthPhase::NeedCode
        | TelegramAuthPhase::NeedTwoFactor => AdapterStatus::Connecting,
    }
}

#[cfg(not(feature = "telegram-tdlib"))]
fn phase_detail(phase: TelegramAuthPhase, backend: &str) -> String {
    format!(
        "Telegram {phase} queued. Credentials stay in the secret store. {backend}",
        phase = phase.as_str()
    )
}

#[cfg_attr(not(feature = "telegram-tdlib"), allow(dead_code))]
enum LiveCall {
    /// Make, take, or change a voice call.
    Call(calls::CallAction),
    LoadChats,
    OpenChat(String),
    SendText {
        conversation_id: String,
        body: String,
        request: u64,
        reply_to: Option<String>,
    },
    DeleteMessage {
        conversation_id: String,
        message_id: String,
        for_everyone: bool,
    },
    React {
        conversation_id: String,
        message_id: String,
        emoji: String,
        add: bool,
    },
    EditMessage {
        conversation_id: String,
        message_id: String,
        body: String,
    },
    ForwardMessages {
        from_conversation_id: String,
        message_ids: Vec<String>,
        to_conversation_id: String,
        to_topic: ForwardTopic,
    },
    SetTyping {
        conversation_id: String,
        topic: Option<MessageTopic>,
        typing: bool,
    },
    LoadMembers {
        conversation_id: String,
    },
    MarkRead {
        conversation_id: String,
    },
    PressButton {
        conversation_id: String,
        message_id: String,
        data: String,
    },
    SearchMessages {
        conversation_id: Option<String>,
        query: crate::SearchQuery,
        request: u64,
    },
    Resend {
        conversation_id: String,
        message_id: String,
        request: u64,
    },
    LoadOlder {
        conversation_id: String,
        before_message_id: String,
    },
    OpenTopic {
        conversation_id: String,
        topic: MessageTopic,
    },
    LoadOlderTopic {
        conversation_id: String,
        topic: MessageTopic,
        before_message_id: String,
    },
    SendTopicText {
        conversation_id: String,
        topic: MessageTopic,
        body: String,
        request: u64,
        reply_to: Option<String>,
    },
    DownloadFile {
        file_id: i32,
        secret: bool,
    },
    DownloadVoice {
        file_id: i32,
    },
    DownloadVideo {
        file_id: i32,
    },
    DownloadDocument {
        file_id: i32,
    },
    SendMedia {
        conversation_id: String,
        topic: Option<MessageTopic>,
        files: Vec<crate::media::OutgoingFile>,
        caption: String,
        request: u64,
    },
}

impl TelegramAdapter {
    fn dispatch_live(&mut self, events: &EventTx, call: LiveCall) -> Result<(), AdapterError> {
        #[cfg(feature = "telegram-tdlib")]
        {
            let secrets = Arc::clone(&self.secrets);
            let source = self.api_source.clone();
            match call {
                LiveCall::LoadChats => self.tdlib.load_chats(secrets, source, events),
                LiveCall::Call(action) => self.tdlib.enqueue_message_action(
                    tdlib::TdlibCommand::Call(action),
                    secrets,
                    source,
                    events,
                ),
                LiveCall::OpenChat(conversation_id) => {
                    self.tdlib
                        .open_chat(conversation_id, secrets, source, events);
                }
                LiveCall::SendText {
                    conversation_id,
                    body,
                    request,
                    reply_to,
                } => {
                    self.tdlib.send_text(
                        conversation_id,
                        body,
                        request,
                        reply_to,
                        secrets,
                        source,
                        events,
                    );
                }
                LiveCall::LoadOlder {
                    conversation_id,
                    before_message_id,
                } => {
                    self.tdlib.load_older(
                        conversation_id,
                        before_message_id,
                        secrets,
                        source,
                        events,
                    );
                }
                LiveCall::Resend {
                    conversation_id,
                    message_id,
                    request,
                } => {
                    self.tdlib.resend(
                        conversation_id,
                        message_id,
                        request,
                        secrets,
                        source,
                        events,
                    );
                }
                LiveCall::OpenTopic {
                    conversation_id,
                    topic,
                } => {
                    self.tdlib
                        .open_topic(conversation_id, topic, secrets, source, events);
                }
                LiveCall::LoadOlderTopic {
                    conversation_id,
                    topic,
                    before_message_id,
                } => {
                    self.tdlib.load_older_topic(
                        conversation_id,
                        topic,
                        before_message_id,
                        secrets,
                        source,
                        events,
                    );
                }
                LiveCall::SendTopicText {
                    conversation_id,
                    topic,
                    body,
                    request,
                    reply_to,
                } => {
                    self.tdlib.send_topic_text(
                        conversation_id,
                        topic,
                        body,
                        request,
                        reply_to,
                        secrets,
                        source,
                        events,
                    );
                }
                LiveCall::DownloadFile { file_id, secret } => {
                    self.tdlib
                        .download_file(file_id, secret, secrets, source, events);
                }
                LiveCall::DownloadVoice { file_id } => {
                    self.tdlib.download_voice(file_id, secrets, source, events);
                }
                LiveCall::DownloadVideo { file_id } => {
                    self.tdlib.download_video(file_id, secrets, source, events);
                }
                LiveCall::DownloadDocument { file_id } => {
                    self.tdlib
                        .download_document(file_id, secrets, source, events);
                }
                LiveCall::DeleteMessage {
                    conversation_id,
                    message_id,
                    for_everyone,
                } => {
                    self.tdlib.enqueue_message_action(
                        tdlib::TdlibCommand::DeleteMessage {
                            conversation_id,
                            message_id,
                            for_everyone,
                        },
                        secrets,
                        source,
                        events,
                    );
                }
                LiveCall::React {
                    conversation_id,
                    message_id,
                    emoji,
                    add,
                } => {
                    self.tdlib.enqueue_message_action(
                        tdlib::TdlibCommand::React {
                            conversation_id,
                            message_id,
                            emoji,
                            add,
                        },
                        secrets,
                        source,
                        events,
                    );
                }
                LiveCall::EditMessage {
                    conversation_id,
                    message_id,
                    body,
                } => {
                    self.tdlib.enqueue_message_action(
                        tdlib::TdlibCommand::EditMessage {
                            conversation_id,
                            message_id,
                            body,
                        },
                        secrets,
                        source,
                        events,
                    );
                }
                LiveCall::ForwardMessages {
                    from_conversation_id,
                    message_ids,
                    to_conversation_id,
                    to_topic,
                } => {
                    self.tdlib.enqueue_message_action(
                        tdlib::TdlibCommand::ForwardMessages {
                            from_conversation_id,
                            message_ids,
                            to_conversation_id,
                            to_topic,
                        },
                        secrets,
                        source,
                        events,
                    );
                }
                LiveCall::SetTyping {
                    conversation_id,
                    topic,
                    typing,
                } => {
                    self.tdlib.enqueue_message_action(
                        tdlib::TdlibCommand::SetTyping {
                            conversation_id,
                            topic,
                            typing,
                        },
                        secrets,
                        source,
                        events,
                    );
                }
                LiveCall::MarkRead { conversation_id } => {
                    self.tdlib.enqueue_message_action(
                        tdlib::TdlibCommand::MarkRead { conversation_id },
                        secrets,
                        source,
                        events,
                    );
                }
                LiveCall::PressButton {
                    conversation_id,
                    message_id,
                    data,
                } => {
                    self.tdlib.enqueue_message_action(
                        tdlib::TdlibCommand::PressButton {
                            conversation_id,
                            message_id,
                            data,
                        },
                        secrets,
                        source,
                        events,
                    );
                }
                LiveCall::LoadMembers { conversation_id } => {
                    self.tdlib.enqueue_message_action(
                        tdlib::TdlibCommand::LoadMembers { conversation_id },
                        secrets,
                        source,
                        events,
                    );
                }
                LiveCall::SearchMessages {
                    conversation_id,
                    query,
                    request,
                } => {
                    self.tdlib.enqueue_message_action(
                        tdlib::TdlibCommand::SearchMessages {
                            conversation_id,
                            query,
                            request,
                        },
                        secrets,
                        source,
                        events,
                    );
                }
                LiveCall::SendMedia {
                    conversation_id,
                    topic,
                    files,
                    caption,
                    request,
                } => {
                    self.tdlib.send_media(
                        conversation_id,
                        topic,
                        files,
                        caption,
                        request,
                        secrets,
                        source,
                        events,
                    );
                }
            }
            Ok(())
        }
        #[cfg(not(feature = "telegram-tdlib"))]
        {
            let _ = (events, call);
            Err(AdapterError::Unavailable {
                protocol: ProtocolId::Telegram,
                reason: status_text::NO_CLIENT,
            })
        }
    }
}

/// Persist vault keys via the UI keychain-flush path. Never puts values on the event.
#[cfg_attr(not(feature = "telegram-tdlib"), allow(dead_code))]
pub(crate) fn request_secret_flush(events: &EventTx) {
    emit_flush_secrets(events);
}

/// Send `message`, spawning a worker if the slot is empty. On a dead sender,
/// clear the slot, spawn once more, and retry the send. Returns `false` only
/// if both attempts fail (slot is then `None`).
#[cfg_attr(not(feature = "telegram-tdlib"), allow(dead_code))]
pub(crate) fn send_or_respawn<T: Clone>(
    slot: &mut Option<UnboundedSender<T>>,
    message: T,
    mut spawn: impl FnMut() -> UnboundedSender<T>,
) -> bool {
    if slot.is_none() {
        *slot = Some(spawn());
    }
    if slot
        .as_ref()
        .is_some_and(|tx| tx.send(message.clone()).is_ok())
    {
        return true;
    }
    *slot = None;
    *slot = Some(spawn());
    if slot.as_ref().is_some_and(|tx| tx.send(message).is_ok()) {
        return true;
    }
    *slot = None;
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AdapterEvent;
    use crate::secrets::{MemorySecretVault, TelegramSecretKey};

    /// A login phase carries its step's epoch; the host unwraps it.
    fn unstamp(event: AdapterEvent) -> AdapterEvent {
        match event {
            AdapterEvent::Login { event, .. } => *event,
            other => other,
        }
    }

    #[test]
    fn default_build_uses_compile_safe_unavailable_path() {
        assert_eq!(
            TelegramAdapter::uses_tdlib_hook(),
            cfg!(feature = "telegram-tdlib")
        );
        assert!(
            TelegramAdapter::backend_detail().contains("TDLib")
                || TelegramAdapter::uses_tdlib_hook()
        );
    }

    #[test]
    fn capabilities_mark_telegram_supported_official() {
        let caps = TelegramAdapter::capabilities();
        assert_eq!(caps.support, SupportClass::Supported);
        assert!(caps.official_api);
        assert!(caps.short_label.contains("official"));
        assert!(!caps.detail.to_ascii_lowercase().contains("reliable"));
    }

    // A runtime for the live build's `tokio::spawn` (qa R44). The body never
    // awaits, so the worker is never polled and no TDLib client starts.
    #[tokio::test]
    async fn telegram_auth_step_does_not_echo_secrets() {
        let vault = Arc::new(MemorySecretVault::new());
        vault.set_secret(TelegramSecretKey::ApiId, "11111");
        vault.set_secret(TelegramSecretKey::ApiHash, "hash-value");
        let mut adapter = TelegramAdapter::new(Arc::clone(&vault) as Arc<dyn TelegramSecretVault>);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        adapter
            .handle(
                AdapterCommand::TelegramAuth {
                    step: TelegramAuthStep::ApiCredentials,
                    epoch: 0,
                },
                &tx,
            )
            .expect("auth step");
        let mut saw_phase = false;
        while let Ok(event) = rx.try_recv() {
            match unstamp(event) {
                AdapterEvent::TelegramAuth { phase } => {
                    assert_eq!(phase, TelegramAuthPhase::NeedPhone);
                    saw_phase = true;
                }
                AdapterEvent::Status { detail, .. } => {
                    assert!(detail.contains("secret store") || detail.contains("TDLib"));
                    assert!(!detail.contains("11111"));
                    assert!(!detail.contains("hash-value"));
                }
                other => panic!("unexpected event {other:?}"),
            }
        }
        if !uses_tdlib_hook() {
            assert!(saw_phase, "unavailable path must emit NeedPhone");
        }
        let debug = format!(
            "{:?}",
            AdapterCommand::TelegramAuth {
                step: TelegramAuthStep::ApiCredentials,
                epoch: 0
            }
        );
        assert!(debug.contains("ApiCredentials"));
        assert!(!debug.contains("11111"));
        assert!(!debug.contains("hash-value"));
        let adapter_debug = format!("{adapter:?}");
        assert!(!adapter_debug.contains("11111"));
        assert!(!adapter_debug.contains("hash-value"));
    }

    #[test]
    fn unavailable_state_machine_covers_every_messenger_ux_step() {
        if uses_tdlib_hook() {
            return;
        }
        let vault = Arc::new(MemorySecretVault::new());
        vault.set_secret(TelegramSecretKey::ApiId, "11111");
        vault.set_secret(TelegramSecretKey::ApiHash, "hash-value");
        vault.set_secret(TelegramSecretKey::Phone, "+15551234567");
        vault.set_secret(TelegramSecretKey::Code, "12345");
        vault.set_secret(TelegramSecretKey::Password, "2fa-secret");
        let mut adapter = TelegramAdapter::new(Arc::clone(&vault) as Arc<dyn TelegramSecretVault>);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

        let steps = [
            (
                TelegramAuthStep::ApiCredentials,
                TelegramAuthPhase::NeedPhone,
            ),
            (TelegramAuthStep::Phone, TelegramAuthPhase::NeedCode),
            (TelegramAuthStep::Code, TelegramAuthPhase::NeedTwoFactor),
            (TelegramAuthStep::TwoFactor, TelegramAuthPhase::Unavailable),
        ];
        for (step, expected) in steps {
            adapter
                .handle(AdapterCommand::TelegramAuth { step, epoch: 0 }, &tx)
                .expect("step");
            let event = unstamp(rx.try_recv().expect("phase event"));
            match event {
                AdapterEvent::TelegramAuth { phase } => assert_eq!(phase, expected),
                other => panic!("expected phase, got {other:?}"),
            }
            let AdapterEvent::Status { detail, .. } = rx.try_recv().expect("status") else {
                panic!("expected status");
            };
            assert!(!detail.contains("11111"));
            assert!(!detail.contains("hash-value"));
            assert!(!detail.contains("+15551234567"));
            assert!(!detail.contains("12345"));
            assert!(!detail.contains("2fa-secret"));
        }
    }

    #[test]
    fn live_tdlib_loads_chats_and_messages_after_ready() {
        let src = include_str!("tdlib.rs");
        let ready = src.find("AuthorizationState::Ready").expect("ready arm");
        let after_ready = &src[ready..];
        assert!(after_ready.contains("load_main_chats"));
        assert!(src.contains("functions::load_chats"));
        assert!(src.contains("functions::get_chat_history"));
        assert!(src.contains("functions::send_message"));
        assert!(src.contains("live.authorized = true"));
        assert!(!src.contains("telegram:ready"));
        assert!(!src.contains("while let Some"));
        assert!(!src.contains(".phone_number"));
        assert!(src.contains("thinwire-tdlib-recv"));
        let send = fn_body(src, "async fn send_text");
        assert!(
            !send.contains("Message sent."),
            "send_message must not announce success before TDLib confirms it"
        );
        let updates = fn_body(src, "fn apply_chat_update");
        assert!(updates.contains("Update::MessageSendSucceeded"));
        assert!(updates.contains("Message sent."));
        assert!(updates.contains("Update::MessageSendFailed"));
        assert!(updates.contains("Update::DeleteMessages"));
        assert!(updates.contains("update.from_cache"));
        assert!(updates.contains("emit_messages_removed"));
        assert!(updates.contains("Update::MessageEdited"));
        assert!(updates.contains("emit_message_edited"));
        let edit = fn_body(src, "async fn edit_message");
        assert!(
            edit.find("properties.can_be_edited") < edit.find("functions::edit_message_text"),
            "an edit asks Telegram first if the message can change"
        );
        assert!(edit.contains("emit_command_failed"));
        let reply = edit
            .find("Ok(tdlib_rs::enums::Message::Message(edited))")
            .expect("an edit reads the reply of editMessageText");
        assert!(
            reply < edit.find("emit_content(").expect("content")
                && reply < edit.find("emit_message_edited(").expect("edited"),
            "the row changes from the reply, not only from the update queue"
        );
        assert!(updates.contains("emit_content("));
        assert!(
            updates.contains("topic_lists.needs_fetch("),
            "updateForumTopic asks the server only for a changed or new topic"
        );
        let due = fn_body(src, "async fn load_due_forum_topics");
        assert!(
            due.contains("topic_lists.due(") && due.contains("topic_lists.failed("),
            "a failed topic list waits, so each update does not ask the server again"
        );
        let worker = fn_body(src, "fn spawn_tdlib_worker");
        assert_eq!(
            worker.matches("note_slow_step(").count(),
            2,
            "both worker steps log a slow step"
        );
        assert!(updates.contains("set_preview(update.chat_id, \"\", 0)"));
        let open = fn_body(src, "async fn open_chat");
        assert!(open.contains("load_history"));
        assert!(open.contains("emit_history_loaded"));
        assert!(
            !open.contains("open_chat ="),
            "history load must not keep the chat viewed"
        );
        let history = fn_body(src, "async fn load_history");
        assert!(history.contains("functions::view_messages"));
        assert!(history.contains("true,"));
        let chats = fn_body(src, "async fn load_main_chats");
        assert!(chats.contains("emit_chat_list_loaded"));
    }

    // A runtime for the live build's `tokio::spawn` (qa R44). The body never
    // awaits, so the worker is never polled and no TDLib client starts.
    #[tokio::test]
    async fn resend_checks_the_chat_and_uses_tdlib_resend() {
        let mut adapter = TelegramAdapter::memory();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let foreign = adapter.handle(
            AdapterCommand::ResendMessage {
                protocol: ProtocolId::Telegram,
                conversation_id: "telegram:1".into(),
                message_id: "telegram:2:5".into(),
                request: 1,
            },
            &tx,
        );
        assert!(
            foreign
                .expect_err("other chat")
                .to_string()
                .contains("not in this Telegram chat")
        );
        let resend = adapter.handle(
            AdapterCommand::ResendMessage {
                protocol: ProtocolId::Telegram,
                conversation_id: "telegram:1".into(),
                message_id: "telegram:1:5".into(),
                request: 1,
            },
            &tx,
        );
        if uses_tdlib_hook() {
            resend.expect("live resend queues on the worker");
        } else {
            assert!(
                resend
                    .expect_err("feature off")
                    .to_string()
                    .contains(status_text::NO_CLIENT)
            );
        }
        let src = include_str!("tdlib.rs");
        let body = fn_body(src, "async fn resend");
        assert!(body.contains("functions::resend_messages"));
        assert!(body.contains("Delivery::Failed"));
        let mapped = fn_body(src, "fn emit_mapped_message_as");
        assert!(mapped.contains("MessageSendingState::Pending"));
        assert!(mapped.contains("MessageSendingState::Failed"));
    }

    #[test]
    fn live_tdlib_reports_why_a_login_step_failed_and_where_the_code_went() {
        let src = include_str!("tdlib.rs");
        let steps = fn_body(src, "async fn apply_step");
        assert_eq!(
            steps.matches("reject_step(&login, &error)").count(),
            4,
            "phone, code, resend code, password"
        );
        let reject = fn_body(src, "fn reject_step");
        assert!(reject.contains("auth_error_from_tdlib(error.code, &error.message)"));
        assert!(reject.contains("login.rejected(reason)"));
        assert!(reject.contains("TelegramAuthPhase::Failed"));
        let auth = fn_body(src, "async fn apply_authorization");
        assert!(auth.contains("login.code_sent(code_via("));
        let via = fn_body(src, "fn code_via");
        assert!(via.contains("Kind::SmsWord(_) | Kind::SmsPhrase(_) => TelegramCodeVia::SmsWord"));
        assert!(TelegramCodeVia::Sms.digits_only());
        assert!(!TelegramCodeVia::SmsWord.digits_only(), "qa R14");
        assert!(!auth.contains("optional 2FA"));
        assert!(!src.contains("TDLib worker is not running"));
    }

    #[test]
    fn live_tdlib_maps_message_dates_and_group_chats() {
        let src = include_str!("tdlib.rs");
        let mapped = fn_body(src, "fn emit_mapped_message_as");
        assert!(mapped.contains("sent_at: i64::from(message.date)"));
        // Only `updateNewMessage` is a live message that can notify (#32).
        assert!(mapped.contains("ChatMessage { arrival, ..mapped }"));
        let updates = fn_body(src, "fn apply_chat_update");
        let new_message = &updates[updates.find("Update::NewMessage").expect("new")..];
        let new_message = &new_message[..new_message
            .find("Update::MessageSendSucceeded")
            .expect("next")];
        assert!(new_message.contains("Arrival::Live"));
        assert_eq!(
            src.matches("Arrival::Live").count(),
            1,
            "no other live path"
        );
        assert!(updates.contains("Update::ChatNotificationSettings"));
        assert!(updates.contains("Update::ScopeNotificationSettings"));
        assert!(updates.contains("Update::ChatPhoto"));
        assert!(updates.contains("set_photo"));
        let small = fn_body(src, "fn small_photo_id");
        assert!(small.contains("photo.small.id"));
        assert!(
            !small.contains("has_animation"),
            "the animated variant stays unused"
        );
        let chat = fn_body(src, "fn note_chat");
        assert!(chat.contains("i64::from(message.date)"));
        assert!(chat.contains("ChatType::BasicGroup(_) => true"));
        assert!(chat.contains("!group.is_channel"));
        let updates = fn_body(src, "fn apply_chat_update");
        assert!(updates.contains("i64::from(message.date)"));
        assert!(updates.contains("i64::from(update.message.date)"));
    }

    /// The default-build stub follows the parts of the adapter contract that
    /// need no session (ADR 0010). There is no offline TDLib fake yet, so the
    /// kit cannot link Telegram.
    #[cfg(not(feature = "telegram-tdlib"))]
    #[tokio::test]
    async fn the_stub_follows_the_adapter_contract() {
        let mut kit = crate::contract::Contract::new(Box::new(TelegramAdapter::memory()));
        kit.settle().await;
        kit.check_shutdown().await;
        kit.check_stream();
    }

    #[test]
    fn shutdown_reports_stopped_and_workers_close_tdlib_first() {
        let mut adapter = TelegramAdapter::memory();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        if !uses_tdlib_hook() {
            adapter.shutdown(&tx);
            assert_eq!(
                rx.try_recv().expect("stopped"),
                AdapterEvent::Stopped {
                    protocol: ProtocolId::Telegram
                }
            );
        }
        let src = include_str!("tdlib.rs");
        let stop = &src[src.find("pub fn stop(").expect("stop")
            ..src.find("pub fn shutdown(").expect("shutdown")];
        assert!(
            stop.contains("TdlibCommand::Close"),
            "stop closes, it does not drop"
        );
        let shutdown = fn_body(src, "pub fn shutdown(");
        assert!(shutdown.contains("all_done(&workers)"));
        assert!(shutdown.contains("emit_stopped"));
        assert!(
            shutdown.contains("SHUTDOWN_LIMIT"),
            "shutdown has its own bound"
        );
        assert!(
            src.contains("const SHUTDOWN_LIMIT: Duration = Duration::from_secs(4);"),
            "below the app's 5 s close limit"
        );
        assert!(
            fn_body(src, "fn receiver_idle").contains("dispatcher.running.load"),
            "a thread that never started counts as idle"
        );
        assert!(
            shutdown.contains("receiver_idle()"),
            "exit waits until no thread is in TDLib"
        );
        let worker = fn_body(src, "fn spawn_tdlib_worker");
        assert!(worker.contains("request_close(client_id)"));
        assert!(worker.contains("if closed"));
        let register = worker
            .find("dispatcher.register(client_id)")
            .expect("register");
        let first_request = worker
            .find("set_log_verbosity_level(TDLIB_LOG_LEVEL")
            .expect("first request");
        assert!(
            src.contains("const TDLIB_LOG_LEVEL: i32 = 0;"),
            "TDLib logs fatal errors only: its error lines can hold message text"
        );
        assert!(
            register < first_request,
            "register before the first request"
        );
        let unregister = worker
            .find("dispatcher.unregister(client_id)")
            .expect("unregister");
        let done = worker.rfind("mark_done(&done)").expect("done");
        assert!(unregister < done);
        assert!(fn_body(src, "async fn request_close").contains("functions::close"));
        assert!(
            !src.contains("generation"),
            "no worker is dropped without close"
        );
    }

    #[test]
    fn a_new_client_opens_only_after_the_old_one_released_the_database() {
        let src = include_str!("tdlib.rs");
        let stop = &src[src.find("pub fn stop(").expect("stop")
            ..src.find("pub fn shutdown(").expect("shutdown")];
        assert!(stop.contains("retire_current()"));
        let enqueue = fn_body(src, "fn enqueue(");
        assert!(enqueue.contains("slots.start()"));
        let guard = enqueue
            .find("self.slots.is_shut()")
            .expect("shutdown guard");
        let spawn = enqueue.find("send_or_respawn").expect("spawn");
        assert!(guard < spawn, "no new client after Shutdown (qa R50)");
        let worker = fn_body(src, "fn spawn_tdlib_worker");
        let wait = worker.find("wait_for_retired(&wait_for)").expect("wait");
        let create = worker.find("create_client()").expect("create");
        assert!(
            wait < create,
            "wait before the new client opens the database"
        );
        let timeout = fn_body(src, "async fn wait_for_retired");
        assert!(timeout.contains("RETIRE_TIMEOUT"));
    }

    #[test]
    fn failed_tdlib_parameters_stop_the_login_and_log_safely() {
        let src = include_str!("tdlib.rs");
        let params = fn_body(src, "async fn set_parameters");
        assert!(params.contains("if let Err(error) = result"));
        assert!(fn_body(src, "async fn send_parameters").contains("set_tdlib_parameters("));
        assert!(params.contains("TelegramAuthError::ClientSetup"));
        assert!(params.contains("TelegramAuthPhase::Failed"));
        assert!(params.contains("log_tdlib_error(\"setTdlibParameters\""));
        let log = fn_body(src, "fn log_tdlib_error");
        assert!(log.contains("loggable_tdlib_message"));
    }

    #[test]
    fn live_tdlib_moves_a_keyless_data_folder_aside_before_it_opens() {
        let src = include_str!("tdlib.rs");
        let params = fn_body(src, "async fn set_parameters");
        let settled = params
            .find("secrets.secrets_hydrated()")
            .expect("settled read");
        let check = params
            .find("move_aside_if_keyless(&dir, has_key)")
            .expect("check");
        let key = params.find("ensure_db_key(").expect("key");
        assert!(
            settled < check,
            "a failed hydrate must not look like a missing key"
        );
        assert!(check < key, "check the vault before a new key is made");
        assert!(params.contains("data_dir::is_wrong_key_error(error.code, &error.message)"));
        assert!(params.contains("&& moved_to.is_none()"), "retry once only");
        assert!(params.contains("login.data_reset(name)"));
        assert!(
            !src.contains("remove_dir_all"),
            "old data is moved, never deleted"
        );
    }

    #[test]
    fn live_tdlib_uses_a_throwaway_folder_without_a_saving_keychain() {
        let src = include_str!("tdlib.rs");
        let params = fn_body(src, "async fn set_parameters");
        assert!(
            params.contains("tdlib_data_dir(secrets.persists(), &secrets.tdlib_folder_name())")
        );
        let dir = fn_body(src, "fn tdlib_data_dir");
        assert!(dir.contains("data_dir::this_process_session_dir()"));
        let shutdown = &src[src.find("pub fn shutdown(").expect("shutdown")..];
        let shutdown = &shutdown[..shutdown.find("\n    }\n").expect("end")];
        let idle = shutdown.find("receiver_idle()").expect("idle");
        let remove = shutdown
            .find("data_dir::remove_this_process_session_dir()")
            .expect("throwaway folder is removed at a clean exit");
        assert!(idle < remove, "remove only after no thread is in TDLib");
        assert!(
            !TelegramSecretVault::persists(&MemorySecretVault::new()),
            "tests never open the real TDLib folder (qa R45)"
        );
    }

    #[test]
    fn every_tdlib_error_goes_through_the_safe_log() {
        let src = include_str!("tdlib.rs");
        for request in [
            "\"sendMessage (update)\"",
            "\"close\"",
            "\"login step\"",
            "\"loadChats\"",
            "\"viewMessages\"",
            "\"getChatHistory\"",
            "\"getChatHistory (older)\"",
            "\"sendMessageAlbum\"",
            "\"sendMessage\"",
            "\"resendMessages\"",
            "\"setTdlibParameters\"",
        ] {
            assert!(
                src.contains(&format!("log_tdlib_error({request}")),
                "{request}"
            );
        }
        assert_eq!(
            fn_body(src, "fn reject_step")
                .matches("log_tdlib_error(")
                .count(),
            1,
            "the three login arms log through reject_step"
        );
        let log = fn_body(src, "fn log_tdlib_error");
        assert!(log.contains("loggable_tdlib_message(&error.message)"));
        assert!(!log.contains("error.message,"), "raw text is never logged");
    }

    #[test]
    fn data_reset_event_names_the_folder_never_a_path() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        crate::adapter::emit_telegram_data_reset(
            &tx,
            "/home/user/.local/share/thinwire/tdlib.stale-1790000000",
        );
        assert_eq!(
            rx.try_recv().expect("event"),
            AdapterEvent::TelegramDataReset {
                moved_to: "tdlib.stale-1790000000".into()
            }
        );
    }

    #[test]
    fn live_tdlib_reports_a_remote_logout_but_not_its_own_close() {
        let src = include_str!("tdlib.rs");
        let auth = fn_body(src, "async fn apply_authorization");
        let arm = &auth[auth.find("AuthorizationState::LoggingOut").expect("arm")..];
        assert!(arm.contains("was_authorized && !live.closing"));
        assert!(arm.contains("live.ended_elsewhere = true"));
        assert!(
            !auth.contains("emit_telegram_session_ended"),
            "not before Closed (qa R74)"
        );
        let worker = fn_body(src, "fn spawn_tdlib_worker");
        assert!(
            worker.contains("live.closing.mark();"),
            "our Close is not a logout"
        );
        let dropped = worker.find("drop(commands);").expect("drop");
        let done = worker.rfind("mark_done(&done)").expect("done");
        let event = worker
            .find("emit_telegram_session_ended(&events)")
            .expect("event after the loop");
        assert!(
            dropped < done && done < event,
            "the next command must start a new client"
        );
    }

    #[test]
    fn resend_code_uses_tdlib_resend_and_the_stub_stays_on_the_code_step() {
        let src = include_str!("tdlib.rs");
        let steps = fn_body(src, "async fn apply_step");
        let arm = &steps[steps.find("TelegramAuthStep::ResendCode").expect("arm")..];
        let arm = &arm[..arm.find("TelegramAuthStep::Code").expect("next arm")];
        assert!(arm.contains("functions::resend_authentication_code("));
        assert!(arm.contains("ResendCodeReason::UserRequest"));
        assert!(arm.contains("reject_step(&login, &error)"));
        assert!(!arm.contains("set_authentication_phone_number"));
        if uses_tdlib_hook() {
            return;
        }
        let vault = Arc::new(MemorySecretVault::new());
        vault.set_secret(TelegramSecretKey::ApiId, "11111");
        vault.set_secret(TelegramSecretKey::ApiHash, "hash-value");
        let mut adapter = TelegramAdapter::new(Arc::clone(&vault) as Arc<dyn TelegramSecretVault>);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        adapter
            .handle(
                AdapterCommand::TelegramAuth {
                    step: TelegramAuthStep::ResendCode,
                    epoch: 0,
                },
                &tx,
            )
            .expect("resend");
        assert_eq!(
            rx.try_recv().expect("phase"),
            AdapterEvent::Login {
                epoch: 0,
                event: Box::new(AdapterEvent::TelegramAuth {
                    phase: TelegramAuthPhase::NeedCode
                }),
            }
        );
    }

    #[test]
    fn live_tdlib_drops_a_chat_that_left_the_main_list() {
        let src = include_str!("tdlib.rs");
        let updates = fn_body(src, "fn apply_chat_update");
        let arm = &updates[updates.find("Update::ChatLastMessage").expect("arm")..];
        let arm = &arm[..arm.find("Update::NewMessage").expect("next arm")];
        assert!(arm.contains("set_main_position(update.chat_id, main_order(&update.positions))"));
        assert!(
            !arm.contains("if let Some(order) = main_order"),
            "None must not be ignored"
        );
    }

    #[test]
    fn a_refused_send_names_its_chat_and_request() {
        let mut adapter = TelegramAdapter::memory();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let _ = adapter.handle(
            AdapterCommand::SendText {
                protocol: ProtocolId::Telegram,
                conversation_id: "telegram:42".into(),
                body: "   ".into(),
                request: 7,
                reply_to: None,
            },
            &tx,
        );
        let mut rejected = Vec::new();
        while let Ok(event) = rx.try_recv() {
            if let AdapterEvent::SendRejected {
                conversation_id,
                request,
                ..
            } = event
            {
                rejected.push((conversation_id, request));
            }
        }
        assert_eq!(rejected, vec![("telegram:42".to_string(), 7)]);
        let src = include_str!("tdlib.rs");
        let send = fn_body(src, "async fn send_text");
        assert_eq!(
            send.matches("rejected();").count(),
            4,
            "not ready, bad chat id, empty text, and TDLib error each name the send"
        );
        let pending = send.find("OutgoingUpdate::Listed").expect("pending row");
        let accepted = send
            .find("emit_send_accepted(events, ProtocolId::Telegram, conversation_id, request)")
            .expect("acceptance names the send");
        assert!(pending < accepted, "the pending row comes first");
    }

    /// A typing state does not wait in the worker loop: a round trip there
    /// stalls every later update. A client that is not linked sends none.
    #[test]
    fn typing_goes_out_off_the_worker_loop_and_only_when_linked() {
        let src = include_str!("tdlib.rs");
        let start = src.find("TdlibCommand::SetTyping {").expect("worker arm");
        let arm = &src[start..start + 700];
        let linked = arm.find("live.linked()").expect("linked check");
        let spawn = arm
            .find("tokio::spawn(send_typing(client_id, chat_id, topic, typing))")
            .expect("spawned send");
        assert!(linked < spawn);
        let body = fn_body(src, "async fn send_typing");
        assert!(body.contains("ChatAction::Typing") && body.contains("ChatAction::Cancel"));
        assert!(body.contains("functions::send_chat_action("));
    }

    /// "Mark as read" does not wait in the worker loop, and a client that is
    /// not linked sends nothing. It moves the read point to the newest
    /// message and clears the unread mark and the mentions.
    #[test]
    fn mark_read_goes_out_off_the_worker_loop_and_only_when_linked() {
        let src = include_str!("tdlib.rs");
        let start = src
            .find("TdlibCommand::MarkRead { conversation_id } => {")
            .expect("worker arm");
        let arm = &src[start..start + 600];
        let linked = arm.find("live.linked()").expect("linked check");
        let spawn = arm
            .find("tokio::spawn(mark_chat_read(client_id, chat_id))")
            .expect("spawned read");
        assert!(linked < spawn);
        let body = fn_body(src, "async fn mark_chat_read");
        assert!(body.contains("functions::get_chat("));
        assert!(body.contains("functions::view_messages(chat_id, vec![newest], None, true"));
        assert!(body.contains("functions::toggle_chat_is_marked_as_unread(chat_id, false"));
        assert!(body.contains("functions::read_all_chat_mentions("));
    }

    /// The member list does not wait in the worker loop, and a client that
    /// is not linked asks for none. A send, a caption, and an edit read the
    /// people with no username, so a name becomes a text mention.
    #[test]
    fn members_load_off_the_worker_loop_and_a_send_reads_them() {
        let src = include_str!("tdlib.rs");
        let start = src
            .find("TdlibCommand::LoadMembers { conversation_id } => {")
            .expect("worker arm");
        let arm = &src[start..start + 700];
        let linked = arm.find("live.linked()").expect("linked check");
        let spawn = arm
            .find("tokio::spawn(load_members(")
            .expect("spawned load");
        assert!(linked < spawn);
        let body = fn_body(src, "async fn load_members");
        assert!(body.contains("functions::search_chat_members("));
        assert!(body.contains("ChatMembersFilter::Bots"), "the bots too");
        assert!(body.contains("members::clear_mentions(people)"));
        assert!(body.contains("AdapterEvent::ChatMembers {"));
        assert!(!body.contains("tracing::"), "no name or id in a log line");
        let send = fn_body(src, "async fn send_text");
        assert!(send.contains("mention_text(&live.members, chat_id, text)"));
        let media = fn_body(src, "async fn send_media");
        assert!(media.contains("mention_text(&live.members, chat_id, text)"));
        let edit = fn_body(src, "async fn edit_message");
        assert!(edit.contains("mention_text(members, chat_id, text)"));
    }

    /// The search of message text does not wait in the worker loop. A
    /// command with a chat asks `searchChatMessages`, and a command with no
    /// chat asks `searchMessages` for the main chat list. Each command gets
    /// one answer, also from a client that is not linked and after a TDLib
    /// error. No query, text, name, or id goes to a log line.
    #[test]
    fn a_message_search_runs_off_the_worker_loop_and_always_answers() {
        let src = include_str!("tdlib.rs");
        let start = src
            .find("TdlibCommand::SearchMessages {")
            .expect("worker arm");
        let arm = &src[start..start + 1500];
        let linked = arm.find("live.linked()").expect("linked check");
        let spawn = arm
            .find("tokio::spawn(search_messages(")
            .expect("spawned search");
        assert!(linked < spawn);
        assert!(
            arm.contains("None => send_found(&events, request, Vec::new()),"),
            "a search that cannot run still answers"
        );
        let body = fn_body(src, "async fn search_messages");
        assert!(body.contains("functions::search_chat_messages("));
        assert!(body.contains("functions::search_messages("));
        assert!(body.contains("Some(tdlib_rs::enums::ChatList::Main)"));
        assert!(body.contains("super::search::found("));
        assert!(body.contains("send_found(&events, request, results);"));
        assert!(!body.contains("log_tdlib_error"), "only the code is logged");
        assert!(body.contains("tracing::warn!(request = name, code = error.code,"));
        assert_eq!(body.matches("tracing::").count(), 1);
    }

    /// Forward sends the ids in increasing order, at most 100 for each
    /// request, and counts what TDLib forwarded.
    #[test]
    fn forward_sends_ordered_batches_and_counts_the_result() {
        let body = fn_body(include_str!("tdlib.rs"), "async fn forward_messages");
        let ids = body
            .find("forward_ids(from_chat, message_ids)")
            .expect("ids");
        let batch = body.find("ids.chunks(FORWARD_BATCH)").expect("batches");
        let call = body.find("functions::forward_messages(").expect("call");
        assert!(ids < batch && batch < call);
        assert!(body.contains("forward_notice(forwarded, ids.len())"));
        // A new topic is made once, before the first batch, and every
        // batch goes into the same topic.
        let create = body
            .find("create_topic(client_id, to_chat, name)")
            .expect("topic");
        assert!(ids < create && create < batch);
        assert!(body[call..].contains("topic.clone(),"));
    }

    #[test]
    fn live_tdlib_takes_the_data_folder_name_from_the_vault() {
        let src = include_str!("tdlib.rs");
        let params = fn_body(src, "async fn set_parameters");
        assert!(
            params.contains("tdlib_data_dir(secrets.persists(), &secrets.tdlib_folder_name())")
        );
        let dir = fn_body(src, "fn tdlib_data_dir");
        assert!(dir.contains("data_dir::persistent_dir(folder_name)"));
        // The resume check reads the same folder as the worker.
        let shared = fn_body(include_str!("data_dir.rs"), "fn persistent_dir");
        assert!(shared.contains("base.push(folder_name)"));
        assert!(!shared.contains("base.push(\"tdlib\")"));
        let check = fn_body(include_str!("data_dir.rs"), "fn has_database");
        assert!(check.contains("persistent_dir(folder_name)"));
        assert_eq!(
            TelegramSecretVault::tdlib_folder_name(&MemorySecretVault::new()),
            crate::secrets::TDLIB_FOLDER
        );
    }

    // A runtime for the live build's `tokio::spawn`. The body never awaits,
    // so the worker is never polled and no TDLib client starts.
    #[tokio::test]
    async fn older_history_requests_are_checked_and_always_end() {
        let mut adapter = TelegramAdapter::memory();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let foreign = adapter.handle(
            AdapterCommand::LoadOlderMessages {
                protocol: ProtocolId::Telegram,
                conversation_id: "telegram:1".into(),
                before_message_id: "telegram:2:50".into(),
                store_cursor: None,
            },
            &tx,
        );
        assert!(
            foreign
                .expect_err("other chat")
                .to_string()
                .contains("not in this Telegram chat")
        );
        assert_eq!(
            rx.try_recv().expect("the request ends"),
            AdapterEvent::OlderHistoryLoaded {
                protocol: ProtocolId::Telegram,
                conversation_id: "telegram:1".into(),
                before_message_id: "telegram:2:50".into(),
                more: false,
                note: None,
                topic: None,
                store_cursor: None,
            }
        );
        let valid = adapter.handle(
            AdapterCommand::LoadOlderMessages {
                protocol: ProtocolId::Telegram,
                conversation_id: "telegram:1".into(),
                before_message_id: "telegram:1:50".into(),
                store_cursor: None,
            },
            &tx,
        );
        if uses_tdlib_hook() {
            valid.expect("queued on the worker");
        } else {
            assert!(
                valid
                    .expect_err("feature off")
                    .to_string()
                    .contains(status_text::NO_CLIENT)
            );
            assert!(matches!(
                rx.try_recv().expect("ends without TDLib"),
                AdapterEvent::OlderHistoryLoaded { more: false, .. }
            ));
        }
        let debug = format!(
            "{:?}",
            AdapterCommand::LoadOlderMessages {
                protocol: ProtocolId::Telegram,
                conversation_id: "telegram:1".into(),
                before_message_id: "telegram:1:50".into(),
                store_cursor: None,
            }
        );
        assert!(debug.contains("telegram:1:50"), "ids only, no secret");
    }

    #[test]
    fn live_tdlib_loads_older_pages_off_the_ui_thread_without_logging_text() {
        let src = include_str!("tdlib.rs");
        // Bounded by hand: `fn_body` looks for the next sync `fn` first.
        let older = &src[src.find("async fn load_older").expect("load_older")
            ..src.find("async fn send_text(").expect("next fn")];
        assert!(older.contains("live.older.begin(chat_id, before)"));
        assert!(older.contains("fetch_older_page(client_id, chat_id, before)"));
        assert!(
            older.contains("PageOutcome::OnlyAnchor"),
            "an anchor-only page is asked once more, not the start"
        );
        assert!(older.contains("live.older.finish(chat_id, before, outcome)"));
        let fetch = &src[src.find("async fn fetch_older_page").expect("fetch")
            ..src.find("async fn send_text(").expect("next fn")];
        assert!(fetch.contains("inbox::OLDER_PAGE_LIMIT"));
        assert!(fetch.contains("functions::get_chat_history("));
        assert!(fetch.contains("inbox::page_outcome(raw_len, older.len())"));
        assert!(older.contains("log_tdlib_error(\"getChatHistory (older)\""));
        assert!(!older.contains("tracing::"), "no message text in logs");
        assert!(
            older.matches("done(").count() + older.matches("end(more, note)").count() >= 5,
            "every path ends the request"
        );
        let worker = fn_body(src, "fn spawn_tdlib_worker");
        assert!(
            worker.contains("TdlibCommand::LoadOlder"),
            "runs on the worker, one command at a time"
        );
    }

    #[test]
    fn a_closing_client_sends_no_login_updates_after_cancel() {
        let src = include_str!("tdlib.rs");
        let stop = &src[src.find("pub fn stop(").expect("stop")
            ..src.find("pub fn shutdown(").expect("shutdown")];
        let mark = stop.find("closing.mark()").expect("stop marks the client");
        let close = stop.find("TdlibCommand::Close").expect("then queues Close");
        assert!(
            mark < close,
            "no login event after Cancel, even before Close is read"
        );
        // `stop` and `log_out` end the client in `end_client`: the mark
        // comes before the last command is queued.
        let end = fn_body(src, "fn end_client");
        let mark = end.find("closing.mark()").expect("end_client marks");
        let queue = end.find("commands.send(last)").expect("then queues");
        assert!(mark < queue);
        assert!(stop.contains("self.end_client(TdlibCommand::Close { cancel })"));
        assert!(stop.contains("self.end_client(TdlibCommand::LogOut)"));
        let auth = fn_body(src, "async fn apply_authorization");
        assert!(
            !auth.contains("emit_telegram_auth("),
            "every login event is gated"
        );
        let ready = &auth[auth.find("AuthorizationState::Ready").expect("ready")..];
        let guard = ready.find("if !login.open()").expect("ready guard");
        let marker = ready.find("TDLIB_SESSION_MARKER").expect("marker");
        assert!(
            guard < marker,
            "a closing client does not link or save a session"
        );
        for body in [
            "async fn apply_step",
            "fn reject_step",
            "async fn set_parameters",
        ] {
            let body = fn_body(src, body);
            assert!(!body.contains("emit_telegram_auth("), "{body}");
            assert!(!body.contains("emit_telegram_auth_rejected("));
        }
    }

    #[test]
    fn a_step_that_fails_after_cancel_cleared_its_secret_is_dropped_at_delivery() {
        use std::sync::atomic::{AtomicU64, Ordering};
        let vault = Arc::new(MemorySecretVault::new());
        vault.set_secret(TelegramSecretKey::ApiId, "11111");
        vault.set_secret(TelegramSecretKey::ApiHash, "hash-value");
        let epoch = Arc::new(AtomicU64::new(0));
        let mut adapter = TelegramAdapter::with_login_epoch(
            Arc::clone(&vault) as Arc<dyn TelegramSecretVault>,
            TelegramApiSource::from_build(),
            Arc::clone(&epoch),
        );
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        // The step passed the epoch check; then Cancel cleared the phone.
        let result = adapter.handle(
            AdapterCommand::TelegramAuth {
                step: TelegramAuthStep::Phone,
                epoch: 0,
            },
            &tx,
        );
        assert!(result.is_err(), "the phone is gone");
        let failed = rx.try_recv().expect("a failure event");
        assert!(
            matches!(failed, AdapterEvent::Login { epoch: 0, .. }),
            "stamped with the step's epoch, not raw: {failed:?}"
        );
        // Cancel's bump then makes the host drop it at delivery.
        epoch.fetch_add(1, Ordering::SeqCst);
        let AdapterEvent::Login { epoch: stamped, .. } = failed else {
            unreachable!()
        };
        assert_ne!(stamped, epoch.load(Ordering::SeqCst));
    }

    #[test]
    fn ready_side_effects_stop_at_cancel_and_roll_back_after_it() {
        let src = include_str!("tdlib.rs");
        // Inbox events stop at the worker once Cancel moves the epoch.
        let linked = &src[src.find("fn linked(&self)").expect("linked")..];
        let linked = &linked[..linked.find("\n    }").expect("end")];
        assert!(linked.contains("self.authorized && self.closing.current()"));
        assert!(fn_body(src, "fn apply_chat_update").contains("let emit = live.linked();"));
        assert!(src.contains("load_main_chats(client_id, live.linked(), &events)"));
        assert!(
            !src.contains("if !live.authorized"),
            "every inbox gate uses linked()"
        );
        let auth = fn_body(src, "async fn apply_authorization");
        let ready = &auth[auth.find("AuthorizationState::Ready").expect("ready")..];
        let ready = &ready[..ready
            .find("AuthorizationState::WaitEmailAddress")
            .expect("next arm")];
        let first_check = ready.find("if !login.open()").expect("check");
        let marker = ready.find("TDLIB_SESSION_MARKER").expect("marker");
        let load = ready.find("load_main_chats(").expect("chat load");
        assert!(first_check < marker);
        assert!(
            ready[marker..load].contains("if !login.open()"),
            "checked again right before the chat load"
        );
        let worker = fn_body(src, "fn spawn_tdlib_worker");
        let close = &worker[worker
            .find("TdlibCommand::Close { cancel }")
            .expect("close")..];
        assert!(close.contains("let signed_in = live.authorized || live.late_ready;"));
        assert!(close.contains("close_kind(signed_in, live.new_login, cancel)"));
        let skip = &ready[..marker];
        assert!(skip.contains("late_ready(live.new_login, live.close_cancel)"));
        assert!(skip.contains("LateReady::Wait => live.late_ready = true"));
        assert!(skip.contains("LateReady::LogOut => request_log_out(client_id).await"));
        let auth_states = &auth[..auth.find("AuthorizationState::Ready").expect("ready")];
        for state in [
            "WaitPhoneNumber =>",
            "WaitCode(state) =>",
            "WaitPassword(_) =>",
        ] {
            let arm = &auth_states[auth_states.find(state).expect(state)..];
            let arm = &arm[..arm.find("login.phase(").expect("phase")];
            assert!(arm.contains("live.new_login = true"), "{state}");
        }
        assert!(
            !ready.contains("new_login = true"),
            "a resumed session goes straight to Ready and is never logged out"
        );
        assert!(close.contains("set_secret(TelegramSecretKey::Session, \"\")"));
        assert!(close.contains("request_log_out(client_id)"));
        assert!(fn_body(src, "async fn request_log_out").contains("functions::log_out"));
        let shutdown = &src[src.find("pub fn shutdown(").expect("shutdown")..];
        assert!(
            shutdown.contains("self.stop_client(false)"),
            "shutdown keeps the session"
        );
    }

    #[test]
    fn live_tdlib_has_one_receive_thread_for_the_process() {
        let src = include_str!("tdlib.rs");
        assert_eq!(src.matches("tdlib_rs::receive()").count(), 1);
        assert_eq!(src.matches(".name(\"thinwire-tdlib-recv\"").count(), 1);
        assert!(src.contains("static DISPATCHER: OnceLock"));
        let receive = fn_body(src, "fn receive_loop");
        assert!(receive.contains("begin_receive()"));
        assert!(receive.contains("end_receive()"));
        assert!(receive.contains("route(client_id, update)"));
        let worker = fn_body(src, "fn spawn_tdlib_worker");
        assert!(
            !worker.contains("thread::Builder"),
            "workers do not start receive threads"
        );
    }

    #[test]
    fn live_tdlib_drops_a_stale_session_marker_on_phone_prompt() {
        let src = include_str!("tdlib.rs");
        let auth = fn_body(src, "async fn apply_authorization");
        let start = auth
            .find("AuthorizationState::WaitPhoneNumber")
            .expect("phone arm");
        let end = auth[start..]
            .find("AuthorizationState::WaitCode")
            .expect("code arm");
        let phone = &auth[start..start + end];
        assert!(phone.contains("set_secret(TelegramSecretKey::Session, \"\")"));
        assert!(phone.contains("request_secret_flush"));
        assert!(phone.contains("TelegramAuthPhase::NeedPhone"));
    }

    fn fn_body<'a>(src: &'a str, name: &str) -> &'a str {
        let start = src.find(name).unwrap_or_else(|| panic!("{name} missing"));
        let rest = &src[start..];
        let end = rest[name.len()..]
            .find("\nfn ")
            .or_else(|| rest[name.len()..].find("\nasync fn "))
            .map(|offset| offset + name.len())
            .unwrap_or(rest.len());
        &rest[..end]
    }

    #[test]
    fn tdlib_generate_db_key_does_not_use_weak_entropy() {
        let src = include_str!("tdlib.rs");
        let start = src
            .find("fn generate_db_key()")
            .expect("generate_db_key must stay in tdlib.rs");
        let rest = &src[start..];
        let end = rest[1..]
            .find("\nfn ")
            .map(|offset| offset + 1)
            .unwrap_or(rest.len());
        let body = &rest[..end];
        assert!(
            body.contains("super::db_key::generate_db_key") || body.contains("getrandom"),
            "generate_db_key must use the CSPRNG path"
        );
        assert!(!body.contains("DefaultHasher"));
        assert!(!body.contains("SystemTime"));
        assert!(!body.contains("UNIX_EPOCH"));
        assert!(!src.contains("process::id"));
        assert!(!include_str!("db_key.rs").contains("DefaultHasher"));
    }

    #[test]
    fn send_or_respawn_sends_on_a_live_channel() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut slot = Some(tx);
        let mut spawned = 0;
        assert!(send_or_respawn(&mut slot, 7u8, || {
            spawned += 1;
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
            tx
        }));
        assert_eq!(spawned, 0);
        assert_eq!(rx.try_recv().expect("message"), 7);
        assert!(slot.is_some());
    }

    #[test]
    fn send_or_respawn_spawns_when_slot_is_empty() {
        let mut slot = None;
        let mut spawned = 0;
        let (hold_tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        assert!(send_or_respawn(&mut slot, 3u8, || {
            spawned += 1;
            hold_tx.clone()
        }));
        assert_eq!(spawned, 1);
        assert_eq!(rx.try_recv().expect("message"), 3);
        assert!(slot.is_some());
    }

    #[test]
    fn send_or_respawn_clears_dead_sender_and_retries_once() {
        let (dead_tx, dead_rx) = tokio::sync::mpsc::unbounded_channel();
        drop(dead_rx);
        let mut slot = Some(dead_tx);
        let mut spawned = 0;
        let (live_tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        assert!(send_or_respawn(&mut slot, 9u8, || {
            spawned += 1;
            live_tx.clone()
        }));
        assert_eq!(spawned, 1);
        assert_eq!(rx.try_recv().expect("retried message"), 9);
        assert!(slot.is_some());
    }

    #[test]
    fn send_or_respawn_fails_only_after_retry_dies() {
        let (dead_tx, dead_rx) = tokio::sync::mpsc::unbounded_channel();
        drop(dead_rx);
        let mut slot = Some(dead_tx);
        let mut spawned = 0;
        assert!(!send_or_respawn(&mut slot, 1u8, || {
            spawned += 1;
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            drop(rx);
            tx
        }));
        assert_eq!(spawned, 1);
        assert!(slot.is_none());
    }

    #[test]
    fn request_secret_flush_event_carries_no_values() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        request_secret_flush(&tx);
        let event = rx.try_recv().expect("flush");
        assert_eq!(event, AdapterEvent::FlushSecrets);
        let debug = format!("{event:?}");
        assert!(debug.contains("FlushSecrets"));
        assert!(!debug.contains("api_hash"));
        assert!(!debug.contains("db_key"));
    }

    // A runtime for the live build's `tokio::spawn` (qa R44). The body never
    // awaits, so the worker is never polled and no TDLib client starts.
    /// An unlink drops the session marker, asks for a keychain flush, and
    /// reports the account as unlinked. The API credentials and the
    /// database key stay for the next login. No event has a secret.
    #[tokio::test]
    async fn unlink_drops_the_session_marker_and_reports_unlinked() {
        let vault = Arc::new(MemorySecretVault::new());
        vault.set_secret(TelegramSecretKey::ApiId, "11111");
        vault.set_secret(TelegramSecretKey::ApiHash, "hash-value");
        vault.set_secret(TelegramSecretKey::Session, "session-marker");
        vault.set_secret(TelegramSecretKey::DbEncryption, "db-key-value");
        let mut adapter = TelegramAdapter::new(Arc::clone(&vault) as Arc<dyn TelegramSecretVault>);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        adapter
            .handle(
                AdapterCommand::Unlink {
                    protocol: ProtocolId::Telegram,
                },
                &tx,
            )
            .expect("unlink");
        assert_eq!(vault.get_secret(TelegramSecretKey::Session), None);
        assert!(vault.get_secret(TelegramSecretKey::ApiId).is_some());
        assert!(vault.get_secret(TelegramSecretKey::DbEncryption).is_some());
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            let debug = format!("{event:?}");
            for secret in ["11111", "hash-value", "session-marker", "db-key-value"] {
                assert!(!debug.contains(secret), "{debug}");
            }
            events.push(event);
        }
        assert_eq!(
            events,
            [
                AdapterEvent::FlushSecrets,
                AdapterEvent::Account {
                    protocol: ProtocolId::Telegram,
                    state: crate::AccountState::Unlinked,
                },
                AdapterEvent::Status {
                    protocol: ProtocolId::Telegram,
                    status: AdapterStatus::Stubbed,
                    detail: UNLINKED_DETAIL.into(),
                },
            ]
        );
    }

    /// The TDLib worker logs out for an unlink, and only closes a client
    /// that is not signed in. The runtime lets go of that worker, so the
    /// next login step starts a new client with no app restart.
    #[test]
    fn the_tdlib_worker_logs_out_for_an_unlink() {
        let src = include_str!("tdlib.rs");
        let arm = &src[src.find("TdlibCommand::LogOut => {").expect("arm")..];
        let arm = &arm[..arm.find("TdlibCommand::Step(step)").expect("next arm")];
        assert!(arm.contains("if live.authorized || live.late_ready {"));
        assert!(arm.contains("set_secret(TelegramSecretKey::Session, \"\")"));
        assert!(arm.contains("request_log_out(client_id).await"));
        assert!(arm.contains("request_close(client_id).await"));
        assert!(arm.contains("live.closing.mark()"));
        let log_out = &src[src.find("pub fn log_out(&mut self)").expect("log_out")..];
        let log_out = &log_out[..log_out.find("\n    }\n").expect("end")];
        assert!(log_out.contains("self.end_client(TdlibCommand::LogOut)"));
        let end = &src[src.find("fn end_client(").expect("end_client")..];
        let end = &end[..end.find("\n    }\n").expect("end")];
        assert!(end.contains("closing.mark()"));
        assert!(end.contains("self.slots.retire_current()"));
    }

    #[tokio::test]
    async fn disconnect_resets_engine_and_does_not_emit_ready() {
        let vault = Arc::new(MemorySecretVault::new());
        vault.set_secret(TelegramSecretKey::ApiId, "11111");
        vault.set_secret(TelegramSecretKey::ApiHash, "hash-value");
        let mut adapter = TelegramAdapter::new(Arc::clone(&vault) as Arc<dyn TelegramSecretVault>);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        adapter
            .handle(
                AdapterCommand::TelegramAuth {
                    step: TelegramAuthStep::ApiCredentials,
                    epoch: 0,
                },
                &tx,
            )
            .expect("auth");
        adapter
            .handle(
                AdapterCommand::Disconnect {
                    protocol: ProtocolId::Telegram,
                },
                &tx,
            )
            .expect("disconnect");
        assert_eq!(adapter.engine.last_phase(), None);
        let mut saw_ready = false;
        while let Ok(event) = rx.try_recv() {
            if let AdapterEvent::TelegramAuth {
                phase: TelegramAuthPhase::Ready,
            } = event
            {
                saw_ready = true;
            }
            let debug = format!("{event:?}");
            assert!(!debug.contains("11111"));
            assert!(!debug.contains("hash-value"));
        }
        assert!(!saw_ready);
    }

    // A runtime for the live build's `tokio::spawn` (qa R44). The body never
    // awaits, so the worker is never polled and no TDLib client starts.
    #[tokio::test]
    async fn inbox_commands_stay_off_the_ui_and_do_not_carry_secrets() {
        let vault = Arc::new(MemorySecretVault::new());
        vault.set_secret(TelegramSecretKey::ApiId, "11111");
        vault.set_secret(TelegramSecretKey::ApiHash, "hash-value");
        let mut adapter = TelegramAdapter::new(Arc::clone(&vault) as Arc<dyn TelegramSecretVault>);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let open = adapter.handle(
            AdapterCommand::OpenChat {
                protocol: ProtocolId::Telegram,
                conversation_id: "telegram:saved".into(),
            },
            &tx,
        );
        assert!(
            open.expect_err("placeholder")
                .to_string()
                .contains("not a Telegram chat")
        );
        let empty = adapter.handle(
            AdapterCommand::SendText {
                protocol: ProtocolId::Telegram,
                conversation_id: "telegram:42".into(),
                body: "   ".into(),
                request: 1,
                reply_to: None,
            },
            &tx,
        );
        assert!(empty.expect_err("blank").to_string().contains("empty"));
        let send = adapter.handle(
            AdapterCommand::SendText {
                protocol: ProtocolId::Telegram,
                conversation_id: "telegram:42".into(),
                body: "hello".into(),
                request: 2,
                reply_to: None,
            },
            &tx,
        );
        let load = adapter.handle(
            AdapterCommand::LoadChats {
                protocol: ProtocolId::Telegram,
            },
            &tx,
        );
        if uses_tdlib_hook() {
            send.expect("live send queues on the worker");
            load.expect("live load queues on the worker");
        } else {
            assert!(
                send.expect_err("feature off")
                    .to_string()
                    .contains(status_text::NO_CLIENT)
            );
            assert!(
                load.expect_err("feature off")
                    .to_string()
                    .contains(status_text::NO_CLIENT)
            );
        }
        while let Ok(event) = rx.try_recv() {
            let debug = format!("{event:?}");
            assert!(!debug.contains("11111"), "{debug}");
            assert!(!debug.contains("hash-value"), "{debug}");
        }
        let command = AdapterCommand::SendText {
            protocol: ProtocolId::Telegram,
            conversation_id: "telegram:42".into(),
            body: "hello".into(),
            request: 3,
            reply_to: None,
        };
        let debug = format!("{command:?}");
        assert!(debug.contains("hello"));
        assert!(!debug.contains("11111"));
        assert!(!debug.contains("hash-value"));
    }

    #[test]
    fn a_step_queued_before_cancel_does_not_emit_a_failure() {
        use std::sync::atomic::{AtomicU64, Ordering};

        let epoch = Arc::new(AtomicU64::new(0));
        let vault = Arc::new(MemorySecretVault::new());
        vault.set_secret(TelegramSecretKey::ApiId, "11111");
        vault.set_secret(TelegramSecretKey::ApiHash, "hash-value");
        vault.set_secret(TelegramSecretKey::Phone, "+15551234567");
        let mut adapter = TelegramAdapter::with_login_epoch(
            Arc::clone(&vault) as Arc<dyn TelegramSecretVault>,
            TelegramApiSource::from_build(),
            Arc::clone(&epoch),
        );
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        // Cancel cleared the phone and bumped the epoch before this step ran.
        vault.set_secret(TelegramSecretKey::Phone, "");
        epoch.store(1, Ordering::SeqCst);
        adapter
            .handle(
                AdapterCommand::TelegramAuth {
                    step: TelegramAuthStep::Phone,
                    epoch: 0,
                },
                &tx,
            )
            .expect("stale step is ignored");
        assert!(
            rx.try_recv().is_err(),
            "no Failed and no error status from a cancelled step"
        );

        let err = adapter
            .handle(
                AdapterCommand::TelegramAuth {
                    step: TelegramAuthStep::Phone,
                    epoch: 1,
                },
                &tx,
            )
            .expect_err("the current client still reports a missing phone");
        assert!(err.to_string().contains("phone"));
        assert!(!err.to_string().contains("+1555"));
        match rx.try_recv().expect("failed phase") {
            AdapterEvent::Login { epoch: 1, event }
                if matches!(
                    *event,
                    AdapterEvent::TelegramAuth {
                        phase: TelegramAuthPhase::Failed
                    }
                ) => {}
            other => panic!("expected Failed stamped with epoch 1, got {other:?}"),
        }
    }

    #[test]
    fn nonnumeric_api_id_emits_failed_phase() {
        let vault = Arc::new(MemorySecretVault::new());
        vault.set_secret(TelegramSecretKey::ApiId, "not-a-number");
        vault.set_secret(TelegramSecretKey::ApiHash, "hash-value");
        let mut adapter = TelegramAdapter::new(Arc::clone(&vault) as Arc<dyn TelegramSecretVault>);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let err = adapter
            .handle(
                AdapterCommand::TelegramAuth {
                    step: TelegramAuthStep::ApiCredentials,
                    epoch: 0,
                },
                &tx,
            )
            .expect_err("nonnumeric");
        assert!(err.to_string().contains("must be a number"));
        assert!(!err.to_string().contains("not-a-number"));
        let event = rx.try_recv().expect("failed phase");
        match event {
            AdapterEvent::Login { epoch: 0, event }
                if matches!(
                    *event,
                    AdapterEvent::TelegramAuth {
                        phase: TelegramAuthPhase::Failed
                    }
                ) => {}
            other => panic!("expected Failed stamped with epoch 0, got {other:?}"),
        }
    }
}
