// SPDX-License-Identifier: AGPL-3.0-only
#![cfg_attr(not(feature = "signal-local"), allow(dead_code))]
//! Disappearing messages.
//!
//! A Signal message can carry a timer (`expire_timer`, in seconds). The
//! message goes away that long after its timer starts. For an own message,
//! the timer starts when it is sent. For a message of another person, Signal
//! starts it when the message is read. This book keeps each message with a
//! timer until it is due:
//!
//! - An own message starts at its send time.
//! - A live message of another person waits until its chat is read here
//!   (the open chat, Mark as read) or on another device (a read sync).
//! - A message of another person that was stored before the book had a record
//!   of it (an older version of the helper) starts at its sent time.
//!
//! Each change of the book is also a change of the store: the worker writes
//! them ([`ExpiryBook::changes`]), so the timers and the messages that wait
//! for a read are the same after a restart.

use std::collections::{BTreeSet, HashMap};

/// The prefix of the `kv` keys of the timers. The chat and the message id
/// follow, so each message has one row.
pub(crate) const TIMER_KEY: &str = "thinwire_timer:";

/// The `kv` key that says that every stored message had its look for a timer.
pub(crate) const READY_KEY: &str = "thinwire_timers_ready";

/// One message with a timer. `T` is what the store needs to delete it.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Timed<T> {
    pub(crate) chat: String,
    pub(crate) id: String,
    /// The sent time, in milliseconds.
    pub(crate) sent: u64,
    pub(crate) timer_ms: u64,
    /// When the timer started. `None`: the message waits for a read.
    pub(crate) start: Option<u64>,
    pub(crate) target: T,
}

/// A log line of a record shows no chat and no id.
impl<T> std::fmt::Debug for Timed<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Timed(<redacted>)")
    }
}

impl<T> Timed<T> {
    fn due(&self) -> Option<u64> {
        self.start.map(|start| start.saturating_add(self.timer_ms))
    }
}

/// One change of the book that the store does not have yet, by the `kv` key
/// of the message.
#[derive(Clone, PartialEq, Eq)]
pub(crate) enum Change<T> {
    Put(Timed<T>),
    Remove,
}

/// The messages with a timer, by due time.
pub(crate) struct ExpiryBook<T> {
    /// Due time and message id, in time order.
    order: BTreeSet<(u64, String)>,
    messages: HashMap<String, Timed<T>>,
    /// The changes to write, by `kv` key. A later change of the same message
    /// takes the place of the earlier one.
    changes: HashMap<String, Change<T>>,
}

impl<T> std::fmt::Debug for Change<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Put(_) => "Put",
            Self::Remove => "Remove",
        })
    }
}

impl<T> Default for ExpiryBook<T> {
    fn default() -> Self {
        Self {
            order: BTreeSet::new(),
            messages: HashMap::new(),
            changes: HashMap::new(),
        }
    }
}

fn timer_key(chat: &str, id: &str) -> String {
    format!("{TIMER_KEY}{chat}\t{id}")
}

impl<T: Clone> ExpiryBook<T> {
    /// The book has this message, due or waiting.
    pub(crate) fn knows(&self, id: &str) -> bool {
        self.messages.contains_key(id)
    }

    /// Add a message. One that the book has does not change.
    pub(crate) fn add(&mut self, message: Timed<T>) {
        if self.knows(&message.id) {
            return;
        }
        self.changes.insert(
            timer_key(&message.chat, &message.id),
            Change::Put(message.clone()),
        );
        self.load(message);
    }

    /// Add a message that the store already has.
    pub(crate) fn load(&mut self, message: Timed<T>) {
        if let Some(at) = message.due() {
            self.order.insert((at, message.id.clone()));
        }
        self.messages.insert(message.id.clone(), message);
    }

    fn take(&mut self, id: &str) -> Option<Timed<T>> {
        let message = self.messages.remove(id)?;
        if let Some(at) = message.due() {
            self.order.remove(&(at, message.id.clone()));
        }
        self.changes
            .insert(timer_key(&message.chat, &message.id), Change::Remove);
        Some(message)
    }

    /// The chat was read at `now`, up to the message sent at `until`: the
    /// timers of its waiting messages up to there start.
    pub(crate) fn read_chat(&mut self, chat: &str, until: u64, now: u64) {
        let waiting: Vec<String> = self
            .messages
            .values()
            .filter(|message| {
                message.chat == chat && message.start.is_none() && message.sent <= until
            })
            .map(|message| message.id.clone())
            .collect();
        for id in waiting {
            if let Some(message) = self.take(&id) {
                self.add(Timed {
                    start: Some(now),
                    ..message
                });
            }
        }
    }

    /// Another device read the message `id` at `now`: its timer and the
    /// timers of the older waiting messages of its chat start.
    pub(crate) fn read_message(&mut self, id: &str, now: u64) {
        let Some(message) = self.messages.get(id) else {
            return;
        };
        let (chat, sent) = (message.chat.clone(), message.sent);
        self.read_chat(&chat, sent, now);
    }

    /// The time of the next due message.
    pub(crate) fn next_due(&self) -> Option<u64> {
        self.order.first().map(|(at, _)| *at)
    }

    /// Take each message that is due at `now`, oldest first.
    pub(crate) fn take_due(&mut self, now: u64) -> Vec<Timed<T>> {
        let mut out = Vec::new();
        while let Some((at, id)) = self.order.first().cloned() {
            if at > now {
                break;
            }
            // The entry goes even when it has no message, so the loop ends.
            self.order.pop_first();
            out.extend(self.take(&id));
        }
        out
    }

    /// The message is gone.
    pub(crate) fn forget(&mut self, id: &str) {
        self.take(id);
    }

    /// The chat is gone: forget its messages.
    pub(crate) fn forget_chat(&mut self, chat: &str) {
        let gone: Vec<String> = self
            .messages
            .values()
            .filter(|message| message.chat == chat)
            .map(|message| message.id.clone())
            .collect();
        for id in gone {
            self.take(&id);
        }
    }

    /// What the store does not have yet, by `kv` key.
    pub(crate) fn changes(&self) -> &HashMap<String, Change<T>> {
        &self.changes
    }

    /// The store has every change now.
    pub(crate) fn saved(&mut self) {
        self.changes.clear();
    }
}

/// The value of a timer in the store. `thread` names the thread of the
/// message for the delete.
#[must_use]
pub(crate) fn encode<T>(message: &Timed<T>, thread: &str) -> Vec<u8> {
    let start = message
        .start
        .map_or_else(|| "-".to_string(), |start| start.to_string());
    format!(
        "{}\t{}\t{start}\t{thread}\t{}\t{}",
        message.sent, message.timer_ms, message.chat, message.id
    )
    .into_bytes()
}

/// Read a stored timer. `thread` reads the name of the thread. A value that
/// does not read gives `None`.
#[must_use]
pub(crate) fn decode<T>(bytes: &[u8], thread: impl Fn(&str) -> Option<T>) -> Option<Timed<T>> {
    let text = std::str::from_utf8(bytes).ok()?;
    let mut parts = text.splitn(6, '\t');
    let sent = parts.next()?.parse().ok()?;
    let timer_ms = parts.next()?.parse().ok()?;
    let start = match parts.next()? {
        "-" => None,
        start => Some(start.parse().ok()?),
    };
    let target = thread(parts.next()?)?;
    let chat = parts.next()?.to_string();
    let id = parts.next()?.to_string();
    (!chat.is_empty() && !id.is_empty()).then_some(Timed {
        chat,
        id,
        sent,
        timer_ms,
        start,
        target,
    })
}

/// The start of the timer of a stored message: the start that its sync
/// transcript gives, else its sent time.
#[must_use]
pub(crate) fn stored_start(sent_millis: u64, transcript_start: Option<u64>) -> u64 {
    transcript_start
        .filter(|start| *start > 0)
        .unwrap_or(sent_millis)
}

/// The timer in milliseconds, or `None` for no timer.
#[must_use]
pub(crate) fn timer_ms(seconds: Option<u32>) -> Option<u64> {
    seconds
        .filter(|seconds| *seconds > 0)
        .map(|seconds| u64::from(seconds) * 1000)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn timed(chat: &str, id: &str, sent: u64, timer_ms: u64, start: Option<u64>) -> Timed<()> {
        Timed {
            chat: chat.into(),
            id: id.into(),
            sent,
            timer_ms,
            start,
            target: (),
        }
    }

    #[test]
    fn a_message_is_due_when_its_timer_ends() {
        let mut book = ExpiryBook::default();
        book.add(timed("ada", "m1", 1_000, 5_000, Some(1_000)));
        book.add(timed("ada", "m2", 2_000, 1_000, Some(2_000)));
        assert_eq!(book.next_due(), Some(3_000));
        assert!(book.take_due(2_999).is_empty());
        let due = book.take_due(3_000);
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].id, "m2");
        assert_eq!(book.next_due(), Some(6_000));
        assert_eq!(book.take_due(10_000).len(), 1);
        assert_eq!(book.next_due(), None);
    }

    #[test]
    fn a_message_of_another_person_waits_for_a_read() {
        let mut book = ExpiryBook::default();
        book.add(timed("ada", "m1", 1, 5_000, None));
        assert!(book.knows("m1"));
        assert_eq!(book.next_due(), None, "no timer runs before the read");
        book.read_chat("bob", u64::MAX, 1_000);
        assert_eq!(
            book.next_due(),
            None,
            "a read of another chat starts nothing"
        );
        book.read_chat("ada", u64::MAX, 10_000);
        assert_eq!(book.next_due(), Some(15_000));
        book.read_chat("ada", u64::MAX, 90_000);
        assert_eq!(book.next_due(), Some(15_000), "a timer starts one time");
    }

    /// A read on the phone names one message. It and the older ones are
    /// read, and a newer one still waits.
    #[test]
    fn a_read_of_one_message_starts_it_and_the_older_ones() {
        let mut book = ExpiryBook::default();
        book.add(timed("ada", "m1", 10, 100, None));
        book.add(timed("ada", "m2", 20, 200, None));
        book.add(timed("ada", "m3", 30, 300, None));
        book.add(timed("bob", "b1", 5, 400, None));
        book.read_message("m2", 1_000);
        book.read_message("unknown", 1_000);
        let due: Vec<String> = book
            .take_due(u64::MAX)
            .into_iter()
            .map(|message| message.id)
            .collect();
        assert_eq!(due, vec!["m1", "m2"]);
        assert!(book.knows("m3"));
        assert!(book.knows("b1"));
    }

    #[test]
    fn a_known_message_does_not_start_again() {
        let mut book = ExpiryBook::default();
        book.add(timed("ada", "m1", 0, 5_000, None));
        book.add(timed("ada", "m1", 0, 5_000, Some(0)));
        assert_eq!(book.next_due(), None, "the stored page does not start it");
    }

    #[test]
    fn a_deleted_chat_forgets_its_timers() {
        let mut book = ExpiryBook::default();
        book.add(timed("ada", "m1", 0, 5, Some(0)));
        book.add(timed("ada", "m2", 0, 5, None));
        book.add(timed("bob", "m3", 0, 9, Some(0)));
        book.add(timed("bob", "m4", 0, 7, Some(0)));
        book.forget_chat("ada");
        book.forget("m4");
        assert!(!book.knows("m1"));
        assert!(!book.knows("m2"));
        assert_eq!(book.next_due(), Some(9));
    }

    /// The store gets the last state of each message one time. A message
    /// that came from the store is no change.
    #[test]
    fn the_changes_are_the_last_state_of_each_message() {
        let mut book = ExpiryBook::default();
        book.load(timed("ada", "old", 0, 5, None));
        assert!(book.changes().is_empty());
        book.add(timed("ada", "m1", 0, 5, None));
        book.read_chat("ada", u64::MAX, 100);
        book.add(timed("ada", "m2", 0, 5, Some(1)));
        book.forget("m2");
        let changes = book.changes();
        assert_eq!(changes.len(), 3);
        assert_eq!(
            changes[&timer_key("ada", "m1")],
            Change::Put(timed("ada", "m1", 0, 5, Some(100)))
        );
        assert_eq!(
            changes[&timer_key("ada", "old")],
            Change::Put(timed("ada", "old", 0, 5, Some(100)))
        );
        assert_eq!(changes[&timer_key("ada", "m2")], Change::Remove);
        book.saved();
        assert!(book.changes().is_empty());
    }

    #[test]
    fn a_stored_timer_reads_back() {
        let thread = |name: &str| (name == "t").then_some(());
        for start in [None, Some(7)] {
            let message = timed("ada", "1000:ada", 1_000, 5_000, start);
            assert_eq!(decode(&encode(&message, "t"), thread), Some(message));
        }
        let message = timed("ada", "1000:ada", 1_000, 5_000, None);
        assert_eq!(decode(&encode(&message, "x"), thread), None);
        assert_eq!(decode(b"broken", thread), None);
        assert_eq!(decode(b"1\t2\tx\tt\tada\tid", thread), None);
    }

    #[test]
    fn a_log_line_shows_no_chat_and_no_id() {
        let mut book = ExpiryBook::default();
        book.add(timed("ada-chat", "secret-id", 1, 5, None));
        let message = timed("ada-chat", "secret-id", 1, 5, None);
        assert!(!format!("{message:?}").contains("ada-chat"));
        assert!(!format!("{:?}", Change::Put(message)).contains("secret-id"));
    }

    #[test]
    fn the_start_of_a_stored_message() {
        assert_eq!(stored_start(1_000, None), 1_000);
        assert_eq!(stored_start(1_000, Some(0)), 1_000);
        assert_eq!(stored_start(1_000, Some(1_500)), 1_500);
        assert_eq!(timer_ms(Some(0)), None);
        assert_eq!(timer_ms(None), None);
        assert_eq!(timer_ms(Some(30)), Some(30_000));
    }
}
