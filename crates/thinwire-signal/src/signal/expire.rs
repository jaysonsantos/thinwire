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
//! - A stored message from before this run starts at its sent time. The read
//!   time of a run before is not kept.

use std::collections::{BTreeSet, HashMap};

/// One message with a timer. `T` is what the store needs to delete it.
#[derive(Debug, Clone)]
pub(crate) struct Due<T> {
    pub(crate) chat: String,
    pub(crate) id: String,
    pub(crate) at: u64,
    pub(crate) target: T,
}

/// The messages with a timer that this run knows, by due time.
#[derive(Debug)]
pub(crate) struct ExpiryBook<T> {
    /// Due time and message id, in time order.
    order: BTreeSet<(u64, String)>,
    due: HashMap<String, Due<T>>,
    /// Messages of another person that wait for a read, for each chat: the
    /// id, the timer in milliseconds, and the target.
    waiting: HashMap<String, Vec<(String, u64, T)>>,
}

impl<T> Default for ExpiryBook<T> {
    fn default() -> Self {
        Self {
            order: BTreeSet::new(),
            due: HashMap::new(),
            waiting: HashMap::new(),
        }
    }
}

impl<T> ExpiryBook<T> {
    /// The book has this message, due or waiting.
    pub(crate) fn knows(&self, chat: &str, id: &str) -> bool {
        self.due.contains_key(id)
            || self
                .waiting
                .get(chat)
                .is_some_and(|list| list.iter().any(|(known, _, _)| known == id))
    }

    /// The timer of the message started at `start` (milliseconds).
    pub(crate) fn start(&mut self, chat: &str, id: &str, start: u64, timer_ms: u64, target: T) {
        if self.knows(chat, id) {
            return;
        }
        let at = start.saturating_add(timer_ms);
        self.order.insert((at, id.to_string()));
        self.due.insert(
            id.to_string(),
            Due {
                chat: chat.to_string(),
                id: id.to_string(),
                at,
                target,
            },
        );
    }

    /// The timer of the message starts when its chat is read.
    pub(crate) fn wait(&mut self, chat: &str, id: &str, timer_ms: u64, target: T) {
        if self.knows(chat, id) {
            return;
        }
        self.waiting
            .entry(chat.to_string())
            .or_default()
            .push((id.to_string(), timer_ms, target));
    }

    /// The chat was read at `now`: the timers of its waiting messages start.
    pub(crate) fn read_chat(&mut self, chat: &str, now: u64) {
        for (id, timer_ms, target) in self.waiting.remove(chat).unwrap_or_default() {
            self.start(chat, &id, now, timer_ms, target);
        }
    }

    /// The time of the next due message.
    pub(crate) fn next_due(&self) -> Option<u64> {
        self.order.first().map(|(at, _)| *at)
    }

    /// Take each message that is due at `now`, oldest first.
    pub(crate) fn take_due(&mut self, now: u64) -> Vec<Due<T>> {
        let mut out = Vec::new();
        while let Some((at, id)) = self.order.first().cloned() {
            if at > now {
                break;
            }
            self.order.pop_first();
            if let Some(due) = self.due.remove(&id) {
                out.push(due);
            }
        }
        out
    }

    /// The chat is gone: forget its messages.
    pub(crate) fn forget_chat(&mut self, chat: &str) {
        self.waiting.remove(chat);
        let gone: Vec<(u64, String)> = self
            .due
            .values()
            .filter(|due| due.chat == chat)
            .map(|due| (due.at, due.id.clone()))
            .collect();
        for key in gone {
            self.due.remove(&key.1);
            self.order.remove(&key);
        }
    }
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

    #[test]
    fn a_message_is_due_when_its_timer_ends() {
        let mut book = ExpiryBook::default();
        book.start("ada", "m1", 1_000, 5_000, ());
        book.start("ada", "m2", 2_000, 1_000, ());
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
        book.wait("ada", "m1", 5_000, ());
        assert!(book.knows("ada", "m1"));
        assert_eq!(book.next_due(), None, "no timer runs before the read");
        book.read_chat("bob", 1_000);
        assert_eq!(
            book.next_due(),
            None,
            "a read of another chat starts nothing"
        );
        book.read_chat("ada", 10_000);
        assert_eq!(book.next_due(), Some(15_000));
    }

    #[test]
    fn a_known_message_does_not_start_again() {
        let mut book = ExpiryBook::default();
        book.wait("ada", "m1", 5_000, ());
        book.start("ada", "m1", 0, 5_000, ());
        assert_eq!(book.next_due(), None, "the stored page does not start it");
        book.read_chat("ada", 100);
        book.start("ada", "m1", 0, 1, ());
        assert_eq!(book.next_due(), Some(5_100));
    }

    #[test]
    fn a_deleted_chat_forgets_its_timers() {
        let mut book = ExpiryBook::default();
        book.start("ada", "m1", 0, 5, ());
        book.wait("ada", "m2", 5, ());
        book.start("bob", "m3", 0, 9, ());
        book.forget_chat("ada");
        assert!(!book.knows("ada", "m1"));
        assert!(!book.knows("ada", "m2"));
        assert_eq!(book.next_due(), Some(9));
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
