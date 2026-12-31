//! Scripted demo adapter (#120). Invented data only: no network, no
//! account, no secret.
//!
//! One [`DemoAdapter`] plays one protocol from a [`DemoScript`]. It answers
//! the commands of the shell the way a real adapter does (ADR 0010, adapter
//! contract), so the demo scenarios in `thinwire-core` drive the core through
//! `Intent` and `AdapterEvent` only. The UI snapshot tests and the headless
//! example use the same scenarios.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::adapter::{
    AccountState, AdapterCommand, AdapterError, AdapterEvent, AdapterStatus, ChatMessage,
    Conversation, Delivery, EventTx, MessageTopic, ProtocolAdapter, ProtocolCapabilities,
    ProtocolId, TelegramAuthError, TelegramAuthPhase, TelegramAuthStep, User, UserId,
};

/// How the demo answers a `SendText`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DemoSend {
    /// The message goes out: a sent row and `SendAccepted`.
    #[default]
    Accept,
    /// The message fails: a failed row and `SendRejected`.
    Reject,
    /// No answer: a pending row stays, and the chat stays locked.
    Hold,
}

/// How the demo answers a `LoadOlderMessages`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DemoOlder {
    /// The page before the anchor, then `OlderHistoryLoaded`.
    #[default]
    Answer,
    /// No answer: the older page stays loading.
    Hold,
}

/// The answer to one Telegram login step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DemoLogin {
    /// Go to this phase.
    Phase(TelegramAuthPhase),
    /// Refuse the step with this error.
    Reject(TelegramAuthError),
}

/// Everything one demo protocol does.
#[derive(Debug, Clone)]
pub struct DemoScript {
    pub caps: ProtocolCapabilities,
    /// Events at start, in order. A linked demo starts with
    /// `Account { Linked }`, then its rows.
    pub start: Vec<AdapterEvent>,
    /// The whole history of each chat, oldest first.
    pub history: HashMap<String, Vec<ChatMessage>>,
    /// The people who send in the history. A sender who is not here has the
    /// id as the name.
    pub users: Vec<User>,
    /// Messages in one history page: `OpenChat` sends the newest page.
    pub page: usize,
    pub send: DemoSend,
    pub older: DemoOlder,
    /// Telegram login: the answer to each step. A step with no entry gets
    /// no answer.
    pub login: Vec<(TelegramAuthStep, DemoLogin)>,
    /// The send time of messages that the demo sends: a fixed time, so a
    /// screen is the same on each run.
    pub now: i64,
}

impl DemoScript {
    /// A linked protocol with these rows and no history.
    #[must_use]
    pub fn linked(caps: ProtocolCapabilities, rows: Vec<Conversation>, now: i64) -> Self {
        let protocol = caps.id;
        let mut start = vec![
            AdapterEvent::Account {
                protocol,
                state: AccountState::Linked,
            },
            AdapterEvent::Status {
                protocol,
                status: AdapterStatus::Ready,
                detail: format!("{} is ready.", protocol.display_name()),
            },
        ];
        start.extend(
            rows.into_iter()
                .map(|conversation| AdapterEvent::ConversationUpsert { conversation }),
        );
        start.push(AdapterEvent::ChatListLoaded { protocol });
        Self {
            caps,
            start,
            history: HashMap::new(),
            users: Vec::new(),
            page: 30,
            send: DemoSend::Accept,
            older: DemoOlder::Answer,
            login: Vec::new(),
            now,
        }
    }

    /// A protocol with no account and no start event. It still answers
    /// `Shutdown`, so a frontend that waits for every adapter to stop does
    /// not wait for its timeout (PR #122 review).
    #[must_use]
    pub fn silent(caps: ProtocolCapabilities, now: i64) -> Self {
        let mut script = Self::unlinked(caps, now);
        script.start.clear();
        script
    }

    /// A protocol with no account: it only reports that it is not set up.
    #[must_use]
    pub fn unlinked(caps: ProtocolCapabilities, now: i64) -> Self {
        let protocol = caps.id;
        Self {
            caps,
            start: vec![AdapterEvent::Status {
                protocol,
                status: AdapterStatus::Stubbed,
                detail: format!("{} is not set up.", protocol.display_name()),
            }],
            history: HashMap::new(),
            users: Vec::new(),
            page: 30,
            send: DemoSend::Accept,
            older: DemoOlder::Answer,
            login: Vec::new(),
            now,
        }
    }
}

/// Work counts of the demo adapters of one host. A frontend compares them
/// with the commands it sent and the events it read, so it knows when every
/// answer is applied, with no timing guess (#120).
#[derive(Debug, Default)]
pub struct DemoCounters {
    started: AtomicU64,
    handled: AtomicU64,
    emitted: AtomicU64,
}

impl DemoCounters {
    /// Commands that the demo adapters handled, `ViewChat` and `Shutdown`
    /// too.
    #[must_use]
    pub fn handled(&self) -> u64 {
        self.handled.load(Ordering::SeqCst)
    }

    /// Demo adapters that ran `start` and sent their start events.
    #[must_use]
    pub fn started(&self) -> u64 {
        self.started.load(Ordering::SeqCst)
    }

    /// Events that the demo adapters sent.
    #[must_use]
    pub fn emitted(&self) -> u64 {
        self.emitted.load(Ordering::SeqCst)
    }
}

/// Plays one [`DemoScript`].
#[derive(Debug)]
pub struct DemoAdapter {
    script: DemoScript,
    counters: Arc<DemoCounters>,
}

impl DemoAdapter {
    #[must_use]
    pub fn new(script: DemoScript) -> Self {
        Self::with_counters(script, Arc::default())
    }

    /// A demo adapter that adds its work to shared counters.
    #[must_use]
    pub const fn with_counters(script: DemoScript, counters: Arc<DemoCounters>) -> Self {
        Self { script, counters }
    }

    fn send(&self, events: &EventTx, event: AdapterEvent) {
        self.counters.emitted.fetch_add(1, Ordering::SeqCst);
        let _ = events.send(event);
    }

    /// Send the sender of a message or of a search result.
    fn send_user(&self, events: &EventTx, id: Option<&UserId>) {
        let Some(id) = id else {
            return;
        };
        let known = self.script.users.iter().find(|user| user.id == *id);
        let user = known
            .cloned()
            .unwrap_or_else(|| User::named(id.clone(), id.as_str()));
        self.send(
            events,
            AdapterEvent::User {
                protocol: self.protocol(),
                user,
            },
        );
    }

    fn send_message(&self, events: &EventTx, message: &ChatMessage) {
        self.send_user(events, message.sender_id.as_ref());
        if let Some(quote) = &message.reply_quote {
            self.send_user(events, quote.sender_id.as_ref());
        }
        self.send(
            events,
            AdapterEvent::MessageReceived {
                message: message.clone(),
            },
        );
    }

    fn protocol(&self) -> ProtocolId {
        self.script.caps.id
    }

    fn open_chat(&self, chat: String, events: &EventTx) {
        let protocol = self.protocol();
        let Some(history) = self.script.history.get(&chat) else {
            self.send(
                events,
                AdapterEvent::CommandFailed {
                    protocol,
                    conversation_id: Some(chat),
                    detail: "The demo has no such chat.".into(),
                },
            );
            return;
        };
        let from = history.len().saturating_sub(self.script.page);
        for message in &history[from..] {
            self.send_message(events, message);
        }
        self.send(
            events,
            AdapterEvent::HistoryLoaded {
                protocol,
                conversation_id: chat,
                store_cursor: None,
            },
        );
    }

    fn open_topic(&self, chat: String, topic: MessageTopic, events: &EventTx) {
        let protocol = self.protocol();
        let Some(history) = self.script.history.get(&chat) else {
            self.send(
                events,
                AdapterEvent::HistoryLoaded {
                    protocol,
                    conversation_id: chat,
                    store_cursor: None,
                },
            );
            return;
        };
        let rows: Vec<&ChatMessage> = history
            .iter()
            .filter(|message| message.topic == Some(topic))
            .collect();
        let from = rows.len().saturating_sub(self.script.page);
        for message in &rows[from..] {
            self.send_message(events, message);
        }
        self.send(
            events,
            AdapterEvent::HistoryLoaded {
                protocol,
                conversation_id: chat,
                store_cursor: None,
            },
        );
    }

    fn load_older(&self, chat: String, before: String, events: &EventTx) {
        if self.script.older == DemoOlder::Hold {
            return;
        }
        let protocol = self.protocol();
        let history = self
            .script
            .history
            .get(&chat)
            .map_or(&[][..], Vec::as_slice);
        let end = history
            .iter()
            .position(|message| message.id == before)
            .unwrap_or(0);
        let from = end.saturating_sub(self.script.page);
        for message in &history[from..end] {
            self.send_message(events, message);
        }
        self.send(
            events,
            AdapterEvent::OlderHistoryLoaded {
                protocol,
                conversation_id: chat,
                before_message_id: before,
                more: from > 0,
                note: None,
                topic: None,
                store_cursor: None,
            },
        );
    }

    fn load_older_topic(
        &self,
        chat: String,
        topic: MessageTopic,
        before: String,
        events: &EventTx,
    ) {
        if self.script.older == DemoOlder::Hold {
            return;
        }
        let protocol = self.protocol();
        let history = self
            .script
            .history
            .get(&chat)
            .map(|rows| {
                rows.iter()
                    .filter(|message| message.topic == Some(topic))
                    .cloned()
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let end = history
            .iter()
            .position(|message| message.id == before)
            .unwrap_or(0);
        let from = end.saturating_sub(self.script.page);
        for message in &history[from..end] {
            self.send_message(events, message);
        }
        self.send(
            events,
            AdapterEvent::OlderHistoryLoaded {
                protocol,
                conversation_id: chat,
                before_message_id: before,
                more: from > 0,
                note: None,
                topic: Some(topic),
                store_cursor: None,
            },
        );
    }

    fn send_text(
        &self,
        chat: String,
        topic: Option<MessageTopic>,
        body: String,
        request: u64,
        events: &EventTx,
    ) {
        let protocol = self.protocol();
        let delivery = match self.script.send {
            DemoSend::Accept => Delivery::Sent,
            DemoSend::Reject => Delivery::Failed,
            DemoSend::Hold => Delivery::Pending,
        };
        self.send(
            events,
            AdapterEvent::MessageReceived {
                message: ChatMessage {
                    protocol,
                    conversation_id: chat.clone(),
                    id: format!("{chat}:demo-send-{request}"),
                    body,
                    outbound: true,
                    delivery,
                    sent_at: self.script.now,
                    arrival: crate::Arrival::History,
                    topic,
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
                    sender_id: None,
                    mentions_me: false,
                },
            },
        );
        let answer = match self.script.send {
            DemoSend::Accept => AdapterEvent::SendAccepted {
                protocol,
                conversation_id: chat,
                request,
            },
            DemoSend::Reject => AdapterEvent::SendRejected {
                protocol,
                conversation_id: chat,
                request,
            },
            DemoSend::Hold => return,
        };
        self.send(events, answer);
    }

    fn resend(&self, chat: String, message_id: String, request: u64, events: &EventTx) {
        let protocol = self.protocol();
        let (delivery, answer) = match self.script.send {
            DemoSend::Hold => return,
            DemoSend::Accept => (
                Delivery::Sent,
                AdapterEvent::SendAccepted {
                    protocol,
                    conversation_id: chat.clone(),
                    request,
                },
            ),
            DemoSend::Reject => (
                Delivery::Failed,
                AdapterEvent::SendRejected {
                    protocol,
                    conversation_id: chat.clone(),
                    request,
                },
            ),
        };
        self.send(
            events,
            AdapterEvent::MessageDelivery {
                protocol,
                conversation_id: chat,
                message_id,
                delivery,
            },
        );
        self.send(events, answer);
    }

    /// The messages of the demo history that have `query` in their text,
    /// newest first. Upper and lower case are equal.
    fn search(&self, chat: Option<&str>, query: &str, request: u64, events: &EventTx) {
        let needle = query.trim().to_lowercase();
        let mut found: Vec<&ChatMessage> = self
            .script
            .history
            .iter()
            .filter(|(id, _)| chat.is_none_or(|chat| chat == id.as_str()))
            .flat_map(|(_, rows)| rows)
            .filter(|row| !needle.is_empty() && row.body.to_lowercase().contains(&needle))
            .collect();
        // The map has no order: sort on the time, then on the ids.
        found.sort_by(|a, b| {
            (b.sent_at, &a.conversation_id, &a.id).cmp(&(a.sent_at, &b.conversation_id, &b.id))
        });
        let results = found
            .into_iter()
            .take(crate::FOUND_MESSAGES_LIMIT)
            .inspect(|row| self.send_user(events, row.sender_id.as_ref()))
            .map(|row| crate::FoundMessage {
                conversation_id: row.conversation_id.clone(),
                message_id: row.id.clone(),
                topic: row.topic,
                sender_id: row.sender_id.clone(),
                outbound: row.outbound,
                sent_at: row.sent_at,
                text: crate::FoundMessage::cut_text(&row.body, query),
            })
            .collect();
        self.send(
            events,
            AdapterEvent::MessagesFound {
                protocol: self.protocol(),
                request,
                results,
            },
        );
    }

    fn login(&self, step: TelegramAuthStep, epoch: u64, events: &EventTx) {
        let Some((_, reply)) = self.script.login.iter().find(|(seen, _)| *seen == step) else {
            return;
        };
        let event = match *reply {
            DemoLogin::Phase(phase) => AdapterEvent::TelegramAuth { phase },
            DemoLogin::Reject(error) => AdapterEvent::TelegramAuthRejected { error },
        };
        self.send(
            events,
            AdapterEvent::Login {
                epoch,
                event: Box::new(event),
            },
        );
    }
}

impl ProtocolAdapter for DemoAdapter {
    fn id(&self) -> ProtocolId {
        self.protocol()
    }

    fn capabilities(&self) -> ProtocolCapabilities {
        self.script.caps
    }

    fn view_chat(&mut self, _conversation_id: Option<&str>, _events: &EventTx) {
        self.counters.handled.fetch_add(1, Ordering::SeqCst);
    }

    fn shutdown(&mut self, events: &EventTx) {
        let protocol = self.protocol();
        self.send(events, AdapterEvent::Stopped { protocol });
        self.counters.handled.fetch_add(1, Ordering::SeqCst);
    }

    fn start(&mut self, events: EventTx) {
        for event in &self.script.start {
            self.send(&events, event.clone());
        }
        self.counters.started.fetch_add(1, Ordering::SeqCst);
    }

    fn handle(&mut self, command: AdapterCommand, events: &EventTx) -> Result<(), AdapterError> {
        self.answer(command, events);
        // Count the command only after its events: then "all handled" also
        // means "all sent".
        self.counters.handled.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

impl DemoAdapter {
    fn answer(&self, command: AdapterCommand, events: &EventTx) {
        match command {
            AdapterCommand::OpenChat {
                conversation_id, ..
            } => self.open_chat(conversation_id, events),
            AdapterCommand::OpenTopic {
                conversation_id,
                topic,
                ..
            } => self.open_topic(conversation_id, topic, events),
            AdapterCommand::LoadOlderMessages {
                conversation_id,
                before_message_id,
                ..
            } => self.load_older(conversation_id, before_message_id, events),
            AdapterCommand::LoadOlderTopic {
                conversation_id,
                topic,
                before_message_id,
                ..
            } => self.load_older_topic(conversation_id, topic, before_message_id, events),
            AdapterCommand::LoadChats { protocol } => {
                self.send(events, AdapterEvent::ChatListLoaded { protocol });
            }
            AdapterCommand::SendText {
                conversation_id,
                body,
                request,
                ..
            } => self.send_text(conversation_id, None, body, request, events),
            AdapterCommand::SendTopicText {
                conversation_id,
                topic,
                body,
                request,
                ..
            } => self.send_text(conversation_id, Some(topic), body, request, events),
            AdapterCommand::ResendMessage {
                conversation_id,
                message_id,
                request,
                ..
            } => self.resend(conversation_id, message_id, request, events),
            AdapterCommand::SearchMessages {
                conversation_id,
                query,
                request,
                ..
            } => self.search(conversation_id.as_deref(), query.as_str(), request, events),
            AdapterCommand::TelegramAuth { step, epoch } => self.login(step, epoch, events),
            AdapterCommand::Disconnect { protocol } | AdapterCommand::Unlink { protocol } => self
                .send(
                    events,
                    AdapterEvent::Account {
                        protocol,
                        state: AccountState::Unlinked,
                    },
                ),
            // Connect and the pairing commands have no demo script.
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_772_445_600;

    fn row(id: &str) -> Conversation {
        Conversation {
            protocol: ProtocolId::Telegram,
            id: id.into(),
            title: "Demo".into(),
            participant: "Demo".into(),
            preview: String::new(),
            unread: 0,
            order: 1,
            last_at: NOW,
            is_group: false,
            writable: true,
            muted: false,
            placeholder: false,
            has_topics: false,
            avatar: Default::default(),
            mentions_notify: false,
        }
    }

    fn message(chat: &str, index: usize) -> ChatMessage {
        ChatMessage {
            protocol: ProtocolId::Telegram,
            conversation_id: chat.into(),
            id: format!("{chat}:{index}"),
            body: format!("message {index}"),
            outbound: false,
            delivery: Delivery::Sent,
            sent_at: NOW + i64::try_from(index).unwrap_or_default(),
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
            sender_id: Some(crate::UserId::new("Demo")),
            mentions_me: false,
        }
    }

    /// The demo answers a search from its histories: the messages with the
    /// text, newest first, with the number of the request. A search of one
    /// chat gives only that chat.
    #[test]
    fn the_demo_answers_a_search_from_its_histories() {
        let mut script = DemoScript::linked(crate::fake::CAPABILITIES, Vec::new(), NOW);
        script.history.insert(
            "a".into(),
            (0..3).map(|index| message("a", index)).collect(),
        );
        script.history.insert(
            "b".into(),
            (0..2).map(|index| message("b", index)).collect(),
        );
        let adapter = DemoAdapter::new(script);
        let (events, mut seen) = tokio::sync::mpsc::unbounded_channel();
        let mut search = |chat: Option<&str>, query: &str, request: u64| {
            adapter.answer(
                AdapterCommand::SearchMessages {
                    protocol: adapter.protocol(),
                    conversation_id: chat.map(str::to_owned),
                    query: crate::SearchQuery::new(query),
                    request,
                },
                &events,
            );
            // The people of the results come first (rule 11).
            let answer = std::iter::from_fn(|| seen.try_recv().ok())
                .find(|event| !matches!(event, AdapterEvent::User { .. }));
            match answer.expect("an answer") {
                AdapterEvent::MessagesFound {
                    request: answered,
                    results,
                    ..
                } => {
                    assert_eq!(answered, request);
                    results
                }
                other => panic!("not a search answer: {other:?}"),
            }
        };
        let body = message("a", 1).body;
        let all = search(None, &body.to_uppercase(), 1);
        assert!(!all.is_empty());
        assert!(all.iter().all(|row| row.text == body));
        assert!(
            all.windows(2)
                .all(|pair| pair[0].sent_at >= pair[1].sent_at)
        );
        let one = search(Some("b"), &body, 2);
        assert!(one.iter().all(|row| row.conversation_id == "b"));
        assert!(search(None, "no-such-text", 3).is_empty());
        assert!(
            search(None, " ", 4).is_empty(),
            "an empty text finds nothing"
        );
    }

    /// The demo adapter follows the adapter contract of the shell.
    #[tokio::test]
    async fn the_demo_adapter_follows_the_adapter_contract() {
        let mut script = DemoScript::linked(crate::fake::CAPABILITIES, vec![row("demo:1")], NOW);
        script.history.insert(
            "demo:1".into(),
            (0..5).map(|index| message("demo:1", index)).collect(),
        );
        let mut kit = crate::contract::Contract::new(Box::new(DemoAdapter::new(script)));
        kit.linked().await;
        kit.run_all().await;
    }
}
