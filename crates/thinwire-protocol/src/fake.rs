//! Test double used to prove workers push events without calling UI APIs.

use super::adapter::{
    AccountState, AdapterCommand, AdapterError, AdapterEvent, AdapterStatus, ChatMessage,
    Conversation, Delivery, EventTx, ProtocolAdapter, ProtocolCapabilities, ProtocolId,
    SupportClass, User, UserId, emit_account, emit_conversation, emit_message, emit_status,
    emit_user,
};

/// The one chat of the fake adapter.
const FAKE_CHAT: &str = "fake:chat";

/// Fixed send time for fake messages: 2026-01-02 03:04:05 UTC.
const FAKE_SENT_AT: i64 = 1_767_323_045;

pub(crate) const CAPABILITIES: ProtocolCapabilities = ProtocolCapabilities {
    id: ProtocolId::Telegram,
    support: SupportClass::Supported,
    short_label: "fake adapter",
    detail: "In-process test double. Pushes channel events only.",
    official_api: true,
    allows_user_account_automation: false,
    sends_text: true,
    pages_history: false,
    sends_media: false,
    message_actions: crate::MessageActions::NONE,
    typing: false,
    mentions: false,
    finds_mentions: false,
    message_search: false,
    mark_read: false,
    calls: false,
    adapter_call_sound: false,
    voice_calls_only: false,
};

/// Worker-side fake. Deliberately has no egui/eframe imports.
#[derive(Debug, Default)]
pub struct FakeAdapter {
    started: bool,
}

impl FakeAdapter {
    #[must_use]
    pub const fn new() -> Self {
        Self { started: false }
    }

    #[must_use]
    pub const fn started(&self) -> bool {
        self.started
    }
}

impl ProtocolAdapter for FakeAdapter {
    fn id(&self) -> ProtocolId {
        ProtocolId::Telegram
    }

    fn capabilities(&self) -> ProtocolCapabilities {
        CAPABILITIES
    }

    fn start(&mut self, events: EventTx) {
        self.started = true;
        emit_status(
            &events,
            ProtocolId::Telegram,
            AdapterStatus::Ready,
            "fake adapter ready",
        );
        // The shell drops inbox events of an unlinked protocol (ADR 0010):
        // link before the first row, so tests and examples can seed a view.
        emit_account(&events, ProtocolId::Telegram, AccountState::Linked);
    }

    fn handle(&mut self, command: AdapterCommand, events: &EventTx) -> Result<(), AdapterError> {
        match command {
            AdapterCommand::Connect {
                protocol: ProtocolId::Telegram,
            } => {
                emit_conversation(
                    events,
                    Conversation {
                        protocol: ProtocolId::Telegram,
                        id: FAKE_CHAT.into(),
                        title: "Fake chat".into(),
                        participant: "worker".into(),
                        preview: "Pushed from the worker.".into(),
                        unread: 0,
                        order: 0,
                        last_at: FAKE_SENT_AT,
                        is_group: false,
                        writable: true,
                        placeholder: false,
                        muted: false,
                        has_topics: false,
                        avatar: Default::default(),
                        mentions_notify: false,
                    },
                );
                let sender = User::named(UserId::new("worker"), "worker");
                emit_user(events, ProtocolId::Telegram, sender.clone());
                emit_message(
                    events,
                    ChatMessage {
                        protocol: ProtocolId::Telegram,
                        conversation_id: FAKE_CHAT.into(),
                        id: "fake:chat:1".into(),
                        body: "event from tokio worker".into(),
                        outbound: false,
                        delivery: Delivery::Sent,
                        sent_at: FAKE_SENT_AT,
                        arrival: crate::Arrival::History,
                        topic: None,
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
                        sender_id: Some(sender.id),
                        mentions_me: false,
                    },
                );
                Ok(())
            }
            AdapterCommand::Disconnect {
                protocol: ProtocolId::Telegram,
            }
            | AdapterCommand::Unlink {
                protocol: ProtocolId::Telegram,
            } => {
                emit_status(
                    events,
                    ProtocolId::Telegram,
                    AdapterStatus::Stubbed,
                    "fake adapter disconnected",
                );
                emit_account(events, ProtocolId::Telegram, AccountState::Unlinked);
                Ok(())
            }
            // The adapter contract (ADR 0010): a load ends with its history
            // or a failure, and each send or retry gets an answer.
            AdapterCommand::OpenChat {
                protocol: ProtocolId::Telegram,
                conversation_id,
            } => {
                let event = if conversation_id == FAKE_CHAT {
                    AdapterEvent::HistoryLoaded {
                        protocol: ProtocolId::Telegram,
                        conversation_id,
                        store_cursor: None,
                    }
                } else {
                    AdapterEvent::CommandFailed {
                        protocol: ProtocolId::Telegram,
                        conversation_id: Some(conversation_id),
                        detail: "The fake adapter has no such chat.".into(),
                    }
                };
                let _ = events.send(event);
                Ok(())
            }
            AdapterCommand::SendText {
                protocol: ProtocolId::Telegram,
                conversation_id,
                request,
                ..
            } => {
                let _ = events.send(AdapterEvent::SendAccepted {
                    protocol: ProtocolId::Telegram,
                    conversation_id,
                    request,
                });
                Ok(())
            }
            // The fake keeps no failed messages, so a retry has nothing to send.
            AdapterCommand::ResendMessage {
                protocol: ProtocolId::Telegram,
                conversation_id,
                request,
                ..
            } => {
                let _ = events.send(AdapterEvent::SendRejected {
                    protocol: ProtocolId::Telegram,
                    conversation_id,
                    request,
                });
                Ok(())
            }
            _ => Err(AdapterError::Unavailable {
                protocol: ProtocolId::Telegram,
                reason: "fake adapter does not handle this command",
            }),
        }
    }
}
