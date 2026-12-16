//! One tracker for the sends and retries of every protocol.
//!
//! A chat has at most one send or retry in flight. Only the adapter's
//! `SendAccepted` / `SendRejected` for the same request id ends it. A status
//! (`Connecting`, `Error`), a command failure, or a notice never does. The
//! end of a protocol's session drops its entries, and an entry with no answer
//! after [`SEND_TIMEOUT`] expires (#69).

use std::collections::HashMap;
use std::time::{Duration, Instant};

use thinwire_protocol::{MessageTopic, OutgoingFile, ProtocolId};

/// What is in flight for one chat.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Pending {
    /// New text from the compose field. `body` is the trimmed text, so an
    /// accepted send clears the matching draft only.
    Send {
        request: u64,
        body: String,
        /// The topic the text was typed in. `None` is a chat with no topic.
        /// An accept clears only this thread's compose or draft.
        topic: Option<MessageTopic>,
        /// The photos and videos of the send. An accept clears the tray of
        /// the thread only when it still holds these files.
        files: Vec<OutgoingFile>,
    },
    /// A failed message sent again.
    Retry { request: u64, message_id: String },
    /// Text that a program sent through the control endpoint (ADR 0018).
    /// It is not from the compose field, so its answer changes no compose
    /// text and no draft.
    Control { request: u64 },
}

impl Pending {
    pub(crate) const fn request(&self) -> u64 {
        match self {
            Self::Send { request, .. }
            | Self::Retry { request, .. }
            | Self::Control { request } => *request,
        }
    }
}

/// Longest wait for the adapter's answer to a send or retry. After it, the
/// chat unlocks and the send counts as failed (#69). An adapter answers far
/// sooner: this is a safety net for a lost answer, not the normal path.
pub(crate) const SEND_TIMEOUT: Duration = Duration::from_secs(30);

/// How long an expired entry waits for a late answer. After it, the entry and
/// its text are gone, so the tracker never grows without end (PR #81 review).
pub(crate) const EXPIRED_KEEP: Duration = Duration::from_secs(5 * 60);

/// An entry that expired, and when.
#[derive(Debug)]
struct Expired {
    pending: Pending,
    at: Instant,
}

/// One entry: what is in flight, and since when.
#[derive(Debug)]
struct Open {
    pending: Pending,
    since: Instant,
}

/// Sends and retries in flight, keyed by (protocol, chat).
#[derive(Debug)]
pub(crate) struct SendTracker {
    /// The next request id. Unique for the whole app, never per protocol.
    next: u64,
    open: HashMap<(ProtocolId, String), Open>,
    /// Entries that expired with no answer, by (protocol, chat, request). A
    /// late answer finds them here (PR #81 review): a late accept still means
    /// the message went out. Kept for `EXPIRED_KEEP` only.
    expired: HashMap<(ProtocolId, String, u64), Expired>,
}

impl Default for SendTracker {
    fn default() -> Self {
        Self {
            next: 1,
            open: HashMap::new(),
            expired: HashMap::new(),
        }
    }
}

impl SendTracker {
    /// The request id of this chat's send or retry in flight, if any.
    pub(crate) fn request_of(&self, protocol: ProtocolId, chat: &str) -> Option<u64> {
        self.open
            .get(&(protocol, chat.to_owned()))
            .map(|open| open.pending.request())
    }

    /// Start a send. `None` while this chat already has a send or a retry.
    #[cfg(test)]
    pub(crate) fn begin_send(
        &mut self,
        protocol: ProtocolId,
        chat: &str,
        body: &str,
        topic: Option<MessageTopic>,
        now: Instant,
    ) -> Option<u64> {
        self.begin_send_files(protocol, chat, body, topic, Vec::new(), now)
    }

    /// Start a send of photos and videos. `body` is the caption.
    pub(crate) fn begin_send_files(
        &mut self,
        protocol: ProtocolId,
        chat: &str,
        body: &str,
        topic: Option<MessageTopic>,
        files: Vec<OutgoingFile>,
        now: Instant,
    ) -> Option<u64> {
        self.begin(protocol, chat, now, |request| Pending::Send {
            request,
            body: body.to_owned(),
            topic,
            files,
        })
    }

    /// Start a send of the control endpoint.
    pub(crate) fn begin_control(
        &mut self,
        protocol: ProtocolId,
        chat: &str,
        now: Instant,
    ) -> Option<u64> {
        self.begin(protocol, chat, now, |request| Pending::Control { request })
    }

    /// Start a retry. `None` while this chat already has a send or a retry.
    pub(crate) fn begin_retry(
        &mut self,
        protocol: ProtocolId,
        chat: &str,
        message_id: &str,
        now: Instant,
    ) -> Option<u64> {
        self.begin(protocol, chat, now, |request| Pending::Retry {
            request,
            message_id: message_id.to_owned(),
        })
    }

    fn begin(
        &mut self,
        protocol: ProtocolId,
        chat: &str,
        now: Instant,
        pending: impl FnOnce(u64) -> Pending,
    ) -> Option<u64> {
        let key = (protocol, chat.to_owned());
        if self.open.contains_key(&key) {
            return None;
        }
        let request = self.next;
        self.next += 1;
        self.open.insert(
            key,
            Open {
                pending: pending(request),
                since: now,
            },
        );
        Some(request)
    }

    /// Every chat with a send or retry in flight, oldest first. For the log
    /// at close: it names the chat, never the text.
    pub(crate) fn open_chats(&self) -> Vec<(ProtocolId, String)> {
        let mut open: Vec<(&(ProtocolId, String), &Open)> = self.open.iter().collect();
        open.sort_by_key(|(_, entry)| (entry.since, entry.pending.request()));
        open.into_iter().map(|(key, _)| key.clone()).collect()
    }

    /// No send or retry is in flight in any chat.
    pub(crate) fn is_empty(&self) -> bool {
        self.open.is_empty()
    }

    /// A compose send of this protocol is in flight. A retry is not: its row
    /// already shows "Sending…".
    pub(crate) fn compose_in_flight(&self, protocol: ProtocolId) -> bool {
        self.open
            .iter()
            .any(|(key, open)| key.0 == protocol && matches!(open.pending, Pending::Send { .. }))
    }

    /// A send or retry of this chat is in flight.
    pub(crate) fn in_flight(&self, protocol: ProtocolId, chat: &str) -> bool {
        self.open.contains_key(&(protocol, chat.to_owned()))
    }

    /// The adapter answered `request` for this chat. Returns and removes the
    /// entry only when the request id matches; an old id changes nothing.
    pub(crate) fn settle(
        &mut self,
        protocol: ProtocolId,
        chat: &str,
        request: u64,
    ) -> Option<Pending> {
        let key = (protocol, chat.to_owned());
        if self.open.get(&key).map(|open| open.pending.request()) != Some(request) {
            return None;
        }
        self.open.remove(&key).map(|open| open.pending)
    }

    /// When the oldest entry expires, if any entry is in flight. The core
    /// arms a wake for it, so a frontend that waits on the change signal
    /// pumps at the deadline (PR #81 review).
    pub(crate) fn next_deadline(&self) -> Option<Instant> {
        self.open
            .values()
            .map(|open| open.since + SEND_TIMEOUT)
            .min()
    }

    /// Test hook: move every entry's start, and every expiry, back by `by`.
    #[cfg(test)]
    pub(crate) fn age_for_test(&mut self, by: Duration) {
        for open in self.open.values_mut() {
            open.since -= by;
        }
        for expired in self.expired.values_mut() {
            expired.at -= by;
        }
    }

    /// Remove and return every entry with no answer after `SEND_TIMEOUT`
    /// (#69). `settle_expired` then finds a late answer for one of them.
    pub(crate) fn expire(&mut self, now: Instant) -> Vec<(ProtocolId, String, Pending)> {
        let late: Vec<(ProtocolId, String)> = self
            .open
            .iter()
            .filter(|(_, open)| now.saturating_duration_since(open.since) >= SEND_TIMEOUT)
            .map(|(key, _)| key.clone())
            .collect();
        let expired: Vec<(ProtocolId, String, Pending)> = late
            .into_iter()
            .filter_map(|key| {
                self.open
                    .remove(&key)
                    .map(|open| (key.0, key.1, open.pending))
            })
            .collect();
        for (protocol, chat, pending) in &expired {
            self.expired.insert(
                (*protocol, chat.clone(), pending.request()),
                Expired {
                    pending: pending.clone(),
                    at: now,
                },
            );
        }
        expired
    }

    /// Drop expired entries older than `EXPIRED_KEEP`, with their text. The
    /// core calls it after it applies the queued events, so an answer that
    /// came in time is never lost to the prune (#90 item 3).
    pub(crate) fn prune_expired(&mut self, now: Instant) {
        self.expired
            .retain(|_, expired| now.saturating_duration_since(expired.at) < EXPIRED_KEEP);
    }

    /// This request is still open, or it expired and still waits for a late answer.
    pub(crate) fn tracks(&self, protocol: ProtocolId, request: u64) -> bool {
        self.open
            .iter()
            .any(|((owner, _), open)| *owner == protocol && open.pending.request() == request)
            || self
                .expired
                .keys()
                .any(|(owner, _, id)| *owner == protocol && *id == request)
    }

    /// A late answer for an entry that already expired. Returns and forgets
    /// it; `None` when no expired entry has this request id.
    pub(crate) fn settle_expired(
        &mut self,
        protocol: ProtocolId,
        chat: &str,
        request: u64,
    ) -> Option<Pending> {
        self.expired
            .remove(&(protocol, chat.to_owned(), request))
            .map(|expired| expired.pending)
    }

    /// Stop tracking this chat's retry of `message_id`, if one is in flight.
    /// A late accept of an older retry already sent the message, so a later
    /// answer to the new retry must not move the row (PR #81 review).
    pub(crate) fn drop_retry_of(&mut self, protocol: ProtocolId, chat: &str, message_id: &str) {
        let key = (protocol, chat.to_owned());
        let same = self.open.get(&key).is_some_and(|open| {
            matches!(&open.pending, Pending::Retry { message_id: id, .. } if id == message_id)
        });
        if same {
            self.open.remove(&key);
        }
    }

    /// The sends and retries in flight of one protocol, by chat.
    pub(crate) fn open_of(&self, protocol: ProtocolId) -> Vec<(String, Pending)> {
        self.open
            .iter()
            .filter(|((owner, _), _)| *owner == protocol)
            .map(|((_, chat), open)| (chat.clone(), open.pending.clone()))
            .collect()
    }

    /// The sends and retries of one protocol that expired and still wait for
    /// a late answer (kept for `EXPIRED_KEEP`), oldest request first.
    pub(crate) fn expired_of(&self, protocol: ProtocolId) -> Vec<(String, Pending)> {
        let mut expired: Vec<(String, Pending)> = self
            .expired
            .iter()
            .filter(|((owner, _, _), _)| *owner == protocol)
            .map(|((_, chat, _), expired)| (chat.clone(), expired.pending.clone()))
            .collect();
        expired.sort_by_key(|(_, pending)| pending.request());
        expired
    }

    /// The protocol's session ended: its sends and retries are gone.
    pub(crate) fn drop_protocol(&mut self, protocol: ProtocolId) {
        self.open.retain(|(owner, _), _| *owner != protocol);
        self.expired.retain(|(owner, _, _), _| *owner != protocol);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_send_per_chat_and_the_same_chat_id_in_two_protocols_does_not_block() {
        let mut sends = SendTracker::default();
        let first = sends
            .begin_send(ProtocolId::Slack, "c1", "hi", None, Instant::now())
            .expect("first");
        assert!(
            sends
                .begin_send(ProtocolId::Slack, "c1", "again", None, Instant::now())
                .is_none()
        );
        assert!(
            sends
                .begin_retry(ProtocolId::Slack, "c1", "m1", Instant::now())
                .is_none()
        );
        let other = sends
            .begin_send(ProtocolId::Discord, "c1", "hi", None, Instant::now())
            .expect("another protocol");
        assert_ne!(first, other, "request ids are unique for the app");
        assert!(sends.in_flight(ProtocolId::Slack, "c1"));
        assert!(!sends.in_flight(ProtocolId::Slack, "c2"));
    }

    #[test]
    fn only_the_matching_request_settles() {
        let mut sends = SendTracker::default();
        let request = sends
            .begin_send(
                ProtocolId::Telegram,
                "telegram:1",
                "hi",
                None,
                Instant::now(),
            )
            .expect("send");
        assert_eq!(
            sends.settle(ProtocolId::Telegram, "telegram:1", request + 7),
            None
        );
        assert!(sends.in_flight(ProtocolId::Telegram, "telegram:1"));
        assert_eq!(
            sends.settle(ProtocolId::Telegram, "telegram:1", request),
            Some(Pending::Send {
                request,
                body: "hi".into(),
                topic: None,
                files: Vec::new(),
            })
        );
        assert!(!sends.in_flight(ProtocolId::Telegram, "telegram:1"));
        assert_eq!(
            sends.settle(ProtocolId::Telegram, "telegram:1", request),
            None
        );
    }

    #[test]
    fn a_retry_is_tracked_like_a_send() {
        let mut sends = SendTracker::default();
        let request = sends
            .begin_retry(ProtocolId::WhatsApp, "wa:1", "wa:1:9", Instant::now())
            .expect("retry");
        assert!(
            sends
                .begin_send(ProtocolId::WhatsApp, "wa:1", "new", None, Instant::now())
                .is_none()
        );
        assert_eq!(
            sends.settle(ProtocolId::WhatsApp, "wa:1", request),
            Some(Pending::Retry {
                request,
                message_id: "wa:1:9".into()
            })
        );
    }

    #[test]
    fn drop_protocol_clears_only_that_protocol() {
        let mut sends = SendTracker::default();
        sends.begin_send(ProtocolId::Slack, "c1", "a", None, Instant::now());
        sends.begin_retry(ProtocolId::Slack, "c2", "m", Instant::now());
        sends.begin_send(
            ProtocolId::Telegram,
            "telegram:1",
            "b",
            None,
            Instant::now(),
        );
        sends.drop_protocol(ProtocolId::Slack);
        assert!(!sends.in_flight(ProtocolId::Slack, "c1"));
        assert!(!sends.in_flight(ProtocolId::Slack, "c2"));
        assert!(sends.in_flight(ProtocolId::Telegram, "telegram:1"));
    }

    /// #69: an entry with no answer expires after `SEND_TIMEOUT`. Only
    /// `settle_expired` finds it after that, and only once.
    #[test]
    fn an_unanswered_send_expires() {
        let start = Instant::now();
        let mut sends = SendTracker::default();
        let request = sends
            .begin_send(ProtocolId::Telegram, "telegram:1", "hi", None, start)
            .expect("send");
        sends
            .begin_retry(ProtocolId::Slack, "c1", "m1", start + SEND_TIMEOUT / 2)
            .expect("retry");
        assert!(sends.expire(start + SEND_TIMEOUT / 2).is_empty(), "not yet");
        let late = sends.expire(start + SEND_TIMEOUT);
        assert_eq!(late.len(), 1, "only the older one: {late:?}");
        assert_eq!(late[0].0, ProtocolId::Telegram);
        assert!(!sends.in_flight(ProtocolId::Telegram, "telegram:1"));
        assert!(sends.in_flight(ProtocolId::Slack, "c1"));
        assert_eq!(
            sends.settle(ProtocolId::Telegram, "telegram:1", request),
            None
        );
        assert_eq!(
            sends.settle_expired(ProtocolId::Telegram, "telegram:1", request + 1),
            None,
            "another request"
        );
        assert_eq!(
            sends.settle_expired(ProtocolId::Telegram, "telegram:1", request),
            Some(Pending::Send {
                request,
                body: "hi".into(),
                topic: None,
                files: Vec::new(),
            })
        );
        assert_eq!(
            sends.settle_expired(ProtocolId::Telegram, "telegram:1", request),
            None,
            "only once"
        );
    }

    /// PR #81 review: an expired entry waits `EXPIRED_KEEP` for a late
    /// answer, then it and its text are gone.
    #[test]
    fn an_expired_entry_is_dropped_after_the_keep_window() {
        let start = Instant::now();
        let mut sends = SendTracker::default();
        let request = sends
            .begin_send(ProtocolId::Telegram, "telegram:1", "hi", None, start)
            .expect("send");
        let expired_at = start + SEND_TIMEOUT;
        assert_eq!(sends.expire(expired_at).len(), 1);
        sends.prune_expired(expired_at + EXPIRED_KEEP / 2);
        assert_eq!(sends.expired.len(), 1, "still in the window");
        assert!(sends.expire(expired_at + EXPIRED_KEEP).is_empty());
        assert_eq!(sends.expired.len(), 1, "expire never prunes (#90 item 3)");
        sends.prune_expired(expired_at + EXPIRED_KEEP);
        assert!(sends.expired.is_empty(), "the text is gone");
        assert_eq!(
            sends.settle_expired(ProtocolId::Telegram, "telegram:1", request),
            None
        );
    }

    /// PR #81 review: `drop_retry_of` drops only a retry of that message.
    #[test]
    fn drop_retry_of_drops_only_that_retry() {
        let now = Instant::now();
        let mut sends = SendTracker::default();
        sends
            .begin_retry(ProtocolId::Telegram, "telegram:1", "m1", now)
            .expect("retry");
        sends.drop_retry_of(ProtocolId::Telegram, "telegram:1", "m2");
        assert!(sends.in_flight(ProtocolId::Telegram, "telegram:1"));
        sends.drop_retry_of(ProtocolId::Telegram, "telegram:1", "m1");
        assert!(!sends.in_flight(ProtocolId::Telegram, "telegram:1"));

        sends
            .begin_send(ProtocolId::Telegram, "telegram:1", "m1", None, now)
            .expect("send");
        sends.drop_retry_of(ProtocolId::Telegram, "telegram:1", "m1");
        assert!(
            sends.in_flight(ProtocolId::Telegram, "telegram:1"),
            "a send is not a retry"
        );
    }
}
