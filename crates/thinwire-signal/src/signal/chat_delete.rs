// SPDX-License-Identifier: AGPL-3.0-only
#![cfg_attr(not(feature = "signal-local"), allow(dead_code))]
//! Chats that the user deleted on another device.
//!
//! Signal keeps the contact or the group of a deleted chat, so the chat list
//! of the store still has it. The helper keeps a mark for each deleted chat:
//! the chat id and the sent time of the newest deleted message. A marked chat
//! stays out of the chat list until a newer message comes. The marks stay in
//! the `kv` table of the store, so they stay after a restart.

use std::collections::HashMap;

/// The `kv` key of the marks.
pub(crate) const MARKS_KEY: &str = "thinwire_deleted_chats";

/// The deleted chats: chat id and the time of the newest deleted message.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct DeletedChats {
    marks: HashMap<String, u64>,
}

impl DeletedChats {
    /// Read the stored value. A line that does not read is skipped.
    #[must_use]
    pub(crate) fn decode(bytes: &[u8]) -> Self {
        let text = String::from_utf8_lossy(bytes);
        let marks = text
            .lines()
            .filter_map(|line| {
                let (chat, at) = line.split_once('\t')?;
                let at = at.parse().ok()?;
                (!chat.is_empty()).then(|| (chat.to_string(), at))
            })
            .collect();
        Self { marks }
    }

    /// The stored value: one line for each chat, in a fixed order.
    #[must_use]
    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut lines: Vec<String> = self
            .marks
            .iter()
            .map(|(chat, at)| format!("{chat}\t{at}"))
            .collect();
        lines.sort();
        lines.join("\n").into_bytes()
    }

    #[must_use]
    pub(crate) fn is_deleted(&self, chat: &str) -> bool {
        self.marks.contains_key(chat)
    }

    /// The chat was deleted up to `at`. A later delete keeps the later time.
    pub(crate) fn mark(&mut self, chat: &str, at: u64) {
        let entry = self.marks.entry(chat.to_string()).or_insert(at);
        *entry = (*entry).max(at);
    }

    /// A message newer than the delete came: the chat shows again.
    /// Returns `true` when a mark went.
    pub(crate) fn unmark(&mut self, chat: &str) -> bool {
        self.marks.remove(chat).is_some()
    }

    /// The chat is still deleted for a message sent at `sent`: the message
    /// is not newer than the delete.
    #[must_use]
    pub(crate) fn hides(&self, chat: &str, sent: u64) -> bool {
        self.marks.get(chat).is_some_and(|at| sent <= *at)
    }
}

/// The newest time of the messages that a chat delete names, or `None` when
/// it names none.
#[must_use]
pub(crate) fn delete_bound(times: impl IntoIterator<Item = Option<u64>>) -> Option<u64> {
    times.into_iter().flatten().max()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_marks_survive_a_round_trip() {
        let mut chats = DeletedChats::default();
        chats.mark("signal:ada", 10);
        chats.mark("signal-group:1", 20);
        let read = DeletedChats::decode(&chats.encode());
        assert_eq!(read, chats);
        assert!(read.is_deleted("signal:ada"));
    }

    #[test]
    fn a_bad_line_is_skipped() {
        let read = DeletedChats::decode(b"signal:ada\t10\nbroken\n\t5\nsignal:bob\tx");
        assert!(read.is_deleted("signal:ada"));
        assert!(!read.is_deleted("signal:bob"));
        assert_eq!(read.encode(), b"signal:ada\t10".to_vec());
    }

    #[test]
    fn only_a_newer_message_brings_the_chat_back() {
        let mut chats = DeletedChats::default();
        chats.mark("signal:ada", 10);
        chats.mark("signal:ada", 5);
        assert!(chats.hides("signal:ada", 10), "a later delete time stays");
        assert!(!chats.hides("signal:ada", 11));
        assert!(!chats.hides("signal:bob", 1));
        assert!(chats.unmark("signal:ada"));
        assert!(!chats.unmark("signal:ada"));
    }

    #[test]
    fn the_bound_is_the_newest_named_message() {
        assert_eq!(delete_bound([Some(3), None, Some(9)]), Some(9));
        assert_eq!(delete_bound([None]), None);
    }
}
