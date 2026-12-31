// SPDX-License-Identifier: AGPL-3.0-only
//! Secondary-device client. Compiled only with `signal-local`.
//!
//! Presage runs on a tokio task. The egui thread never calls into this module.
//! Provisioning URLs are redacted events. Message text is not logged.
//! Upstream `presage` logs the provisioning URL at info; the binary filter
//! keeps that target at error.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use futures::StreamExt;
use presage::Manager;
use presage::libsignal_service::configuration::SignalServers;
use presage::libsignal_service::content::{ContentBody, DataMessage};
use presage::libsignal_service::prelude::{Content, Uuid};
use presage::libsignal_service::protocol::ServiceId;
use presage::manager::Registered;
use presage::model::contacts::Contact;
use presage::model::groups::Group;
use presage::model::identity::OnNewIdentity;
use presage::model::messages::Received;
use presage::store::Store as _;
use presage::store::{ContentsStore, StateStore, Thread};
use presage_store_sqlite::SqliteStore;
use tokio::sync::{Mutex, mpsc};

use super::path::{
    pending_store_path, prepare_session_dir, signal_session_path, sled_session_present,
    sqlite_store_path,
};
use super::reconnect::{ReceiveLoop, Relink, StreamPoll};
use super::retained_files::*;
use super::wake::AttemptCancel;
use thinwire_protocol::clip::{Clip, ClipKind};
use thinwire_protocol::{
    AccountState, AdapterEvent, AdapterStatus, ChatMessage, Conversation, Delivery, EventTx,
    HistorySkipRun, HistoryStoreCursor, ProtocolId, RedactedPairingSecret, SIGNAL_PREVIOUS_ACCOUNT,
    SIGNAL_RETAINED_RESET, SIGNAL_RETAINED_SETTLED, User, UserId, emit_account, emit_conversation,
    emit_message, emit_status, emit_user, signal_retained_chat, signal_retained_chat_id,
    signal_retained_slot, signal_retained_unreadable_detail,
};

const DATA_DIR_MISSING: &str =
    "Platform app-data directory is unavailable. Signal linking did not start.";
const STORE_FAILED: &str =
    "Signal session store could not be opened under app-data. Nothing was logged.";
const SLED_RELINK: &str = "This build stores the Signal session in SQLite. A session saved by the previous sled store cannot be opened. Link this device again. The old files stay on disk.";
const LINK_FAILED: &str = "Signal linking failed. No provisioning URL was logged.";
const SYNC_FAILED: &str = "Signal chat list could not be read. Message text was not logged.";
const SEND_FAILED: &str = "Signal send failed. The message text was not logged.";
const REACT_FAILED: &str = "Signal did not take the reaction.";
const DELETE_FAILED: &str = "Signal did not delete the message.";
const DISCONNECTED: &str = "Signal disconnected. The receive stream ended.";
const LINKED_READY: &str = "Signal is linked. Experimental client: expect breakage.";

/// The status line after the user unlinked the account.
pub(super) const UNLINKED: &str = "Signal is unlinked. The session on this computer was deleted.";
/// The status line when the files of an unlinked session did not go.
pub(super) const UNLINK_FILES_LEFT: &str = "Signal is unlinked, but thinwire could not delete the session files on this computer. Check that the app-data folder is writable.";

/// Longest wait of the worker for the answer of Signal to an unlink.
const UNLINK_SELF_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// Delete the live session of this account: `session.sqlite`, a pending
/// link file, their SQLite side files, and the audio files of the player.
/// The previous accounts under `retained/` stay. Call it only when no
/// worker has the store open. `false` when a file is still there.
///
/// This call blocks: run it off the async threads.
pub(super) fn delete_live_session() -> bool {
    let Ok(dir) = signal_session_path() else {
        return false;
    };
    let deleted = delete_live_session_in(&dir);
    super::path::clear_voice_files();
    deleted
}

fn delete_live_session_in(dir: &Path) -> bool {
    let live = remove_sqlite_files(&sqlite_store_path(dir)).is_ok();
    let pending = remove_sqlite_files(&pending_store_path(dir)).is_ok();
    live && pending
}

/// How `run` finishes a generation.
enum LinkedEnd {
    /// The phone removed this device.
    DeviceRemoved,
    /// This generation stopped. A worker failure uses this end.
    Stopped,
    /// Cancel or shutdown moved the generation. The owner emits `Unlinked`.
    Superseded,
    /// The keychain refused the read. The store stays.
    ///
    /// `saved` is true when a store file is already on disk. That account
    /// stays linked. A first link has no file, so it does not.
    KeychainDenied { saved: bool },
    /// The encrypted store did not open. The folder was moved aside.
    WrongKey,
    /// The store files could not be moved aside. They stay. The account stays.
    MoveFailed,
    /// A remembered notice found no registration. The helper stays idle.
    /// This end emits nothing: it is not a cancelled link.
    Absent,
}

/// What a failed `receive_messages` means for this generation.
enum OpenStop {
    DeviceRemoved,
    /// The first unauthorized open. Wait, then open once more before deleting keys.
    Confirm,
    Reconnect {
        after: std::time::Duration,
    },
    Superseded,
}

pub(super) struct Outbound {
    pub(super) conversation_id: String,
    pub(super) body: String,
    pub(super) request: u64,
    /// Photos and videos of the message. `body` is then the caption.
    pub(super) files: Vec<thinwire_protocol::OutgoingFile>,
    /// The row id of the message this one replies to.
    pub(super) reply_to: Option<String>,
}

/// Attachments in one Signal message at most.
const SIGNAL_ATTACHMENTS: usize = 32;

/// One page of stored history. The same size as the Telegram older page.
const HISTORY_PAGE: usize = 50;

/// Photo and audio downloads that run at one time.
const MEDIA_DOWNLOADS: usize = 4;
/// Rows one store read may return. One extra row is the older-page cursor.
/// One more tells the page that older rows exist. The store primary key is
/// `(ts, thread_id)`, so a time window can still hold more rows than a page.
const HISTORY_READ_LIMIT: usize = HISTORY_PAGE + 2;
/// The store keeps one row per millisecond per thread. An older page reads
/// strictly before the cursor. Including the cursor filled the limit and then
/// dropped that row, so a full batch looked one short and started a second read.
const HISTORY_SQL_INCLUDES_CURSOR: bool = false;
/// How many distinct store rows one page may scan. Each read is still at
/// most [`HISTORY_READ_LIMIT`]. A widened window does not count a row twice.
/// The check is `seen.len() >= HISTORY_SCAN_CAP`, so an empty page happens
/// at 208 unreadable rows, not only past 208. That page keeps `more` true
/// and returns a store cursor. The next read starts before the oldest
/// scanned row. A shown message id cannot name those rows.
const HISTORY_SCAN_CAP: usize = HISTORY_READ_LIMIT * 4;

pub(super) enum WorkerJob {
    Send(Outbound),
    Older {
        conversation_id: String,
        before_message_id: String,
        /// Exclusive store timestamp. `None` reads before `before_message_id`.
        store_cursor: Option<u64>,
    },
    /// Reread contacts and groups. `LoadChats` sends this.
    Refresh,
    /// The user opened or left a chat. The id is the chat at enqueue time.
    /// Clear that chat's unread count.
    Viewed(Option<String>),
    /// The user marked this chat read from the menu of its row. Clear its
    /// unread count. The open chat does not change.
    MarkRead(String),
    /// The app shows more chats: get their pictures.
    Pictures,
    /// Download the audio of this handle for the player.
    Voice(i32),
    /// Download the video of this handle for the player.
    Video(i32),
    /// Set or remove the reaction of this account on one message.
    React {
        conversation_id: String,
        message_id: String,
        emoji: String,
        add: bool,
    },
    /// Delete an own message for every member of the chat.
    Delete {
        conversation_id: String,
        message_id: String,
    },
    /// The user unlinks the account: ask Signal to remove this device. The
    /// answer is `true` when Signal confirmed it. The worker then leaves the
    /// receive loop. The link owner deletes the session.
    Unlink(tokio::sync::oneshot::Sender<bool>),
}

/// The chat pictures that this link looked for, and the chats that the app
/// showed. The first chats of the list need no request of the app.
#[derive(Default)]
struct PictureAsks {
    /// Shown chats that no lookup took yet.
    waiting: Vec<String>,
    /// Every chat that the app showed in this run.
    shown: std::collections::HashSet<String>,
    /// The chats that this link looked for.
    asked: std::collections::HashSet<String>,
}

impl PictureAsks {
    /// A new link asks again for each shown chat.
    fn new_link(&mut self) {
        self.asked.clear();
        self.waiting = self.shown.iter().cloned().collect();
    }

    /// `true`: the app shows this chat for the first time in this run.
    fn show(&mut self, id: String) -> bool {
        let new = self.shown.insert(id.clone());
        if new {
            self.waiting.push(id);
        }
        new
    }

    /// `true`: this link did not look for the picture of this chat yet.
    fn claim(&mut self, id: &str) -> bool {
        self.asked.insert(id.to_owned())
    }

    fn take_waiting(&mut self) -> Vec<String> {
        let ids = std::mem::take(&mut self.waiting);
        ids.into_iter().filter(|id| self.claim(id)).collect()
    }
}

pub(super) struct Session {
    generation: AtomicU64,
    active: AtomicBool,
    outbound: std::sync::Mutex<Option<mpsc::UnboundedSender<WorkerJob>>>,
    cancel: std::sync::Mutex<AttemptCancel>,
    pairing: AtomicU64,
    sent: Mutex<std::collections::HashMap<String, String>>,
    groups: Mutex<super::group::GroupKeys>,
    viewed: std::sync::Mutex<Option<String>>,
    /// First-page cursors, keyed by chat id. Each `OpenChat` sends the
    /// same cursor. The map keeps one value per chat for this session.
    history_resume: std::sync::Mutex<HashMap<String, thinwire_protocol::HistoryStoreCursor>>,
    /// The next worker loads a registration and does not start a new link.
    resume_only: AtomicBool,
    /// One retained publish at a time. The pre-link task and the post-link
    /// publish share it, so their reset and settled lines cannot cross.
    retained_lock: Arc<Mutex<()>>,
    /// Photos and audio handles of the live account.
    media: Arc<super::media::MediaBook>,
    /// Photo and audio downloads that run at one time.
    downloads: Arc<tokio::sync::Semaphore>,
    pictures: std::sync::Mutex<PictureAsks>,
    /// The reactions that this run saw, live and in stored pages, and the
    /// ACI of this account that names its own messages.
    reactions: std::sync::Mutex<(String, super::react::ReactionBook)>,
    /// The live senders with no name that this run looked up one time.
    lookups: std::sync::Mutex<super::names::SenderLookups>,
    /// The photos of a live message download also when its chat is not
    /// open. The app sends the choice (`SetAutoDownload`).
    auto_download: AtomicBool,
    /// Tests pause the pre-link publish here. Production builds have no pause.
    #[cfg(test)]
    prelink_hold: std::sync::Mutex<Option<Arc<tokio::sync::Notify>>>,
}

impl Session {
    pub(super) fn new() -> Self {
        Self {
            generation: AtomicU64::new(0),
            active: AtomicBool::new(false),
            outbound: std::sync::Mutex::new(None),
            cancel: std::sync::Mutex::new(AttemptCancel::new()),
            pairing: AtomicU64::new(0),
            sent: Mutex::new(std::collections::HashMap::new()),
            groups: Mutex::new(super::group::GroupKeys::default()),
            viewed: std::sync::Mutex::new(None),
            history_resume: std::sync::Mutex::new(HashMap::new()),
            resume_only: AtomicBool::new(false),
            retained_lock: Arc::new(Mutex::new(())),
            media: Arc::default(),
            downloads: Arc::new(tokio::sync::Semaphore::new(MEDIA_DOWNLOADS)),
            pictures: std::sync::Mutex::default(),
            reactions: std::sync::Mutex::default(),
            lookups: std::sync::Mutex::default(),
            auto_download: AtomicBool::new(false),
            #[cfg(test)]
            prelink_hold: std::sync::Mutex::new(None),
        }
    }

    /// The ACI of the linked account. Reactions and quotes name its own
    /// messages with it.
    fn set_own_aci(&self, aci: String) {
        self.reactions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .0 = aci;
    }

    fn with_reactions<T>(
        &self,
        action: impl FnOnce(&str, &mut super::react::ReactionBook) -> T,
    ) -> T {
        let mut guard = self
            .reactions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (own, book) = &mut *guard;
        action(own, book)
    }

    /// Pause the next pre-link retained publish until the notify fires.
    /// The live store open does not wait on this.
    #[cfg(test)]
    fn hold_prelink_publish(&self) -> Arc<tokio::sync::Notify> {
        let notify = Arc::new(tokio::sync::Notify::new());
        *self.prelink_hold.lock().expect("prelink hold") = Some(Arc::clone(&notify));
        notify
    }

    #[cfg(test)]
    async fn wait_prelink_hold(&self) {
        let notify = self.prelink_hold.lock().expect("prelink hold").clone();
        if let Some(notify) = notify {
            notify.notified().await;
        }
    }

    fn history_resume_map(
        &self,
    ) -> std::sync::MutexGuard<'_, HashMap<String, thinwire_protocol::HistoryStoreCursor>> {
        // A poisoned lock still holds the cursors. A panic must not drop them.
        self.history_resume
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn stash_history_resume(&self, chat_id: String, cursor: thinwire_protocol::HistoryStoreCursor) {
        self.history_resume_map().insert(chat_id, cursor);
    }

    /// The first-page cursor for `chat_id`. A second `OpenChat` returns the
    /// same value. This does not remove it.
    pub(super) fn history_resume_cursor(
        &self,
        chat_id: &str,
    ) -> Option<thinwire_protocol::HistoryStoreCursor> {
        self.history_resume_map().get(chat_id).cloned()
    }

    pub(super) fn set_resume_only(&self, resume_only: bool) {
        self.resume_only.store(resume_only, Ordering::SeqCst);
    }

    pub(super) fn resume_only(&self) -> bool {
        self.resume_only.load(Ordering::SeqCst)
    }

    pub(super) fn set_pairing(&self, generation: u64) {
        self.pairing.store(generation, Ordering::SeqCst);
    }

    pub(super) fn pairing(&self) -> u64 {
        self.pairing.load(Ordering::SeqCst)
    }

    pub(super) async fn remember(&self, message_id: &str, body: &str) {
        self.sent
            .lock()
            .await
            .insert(message_id.to_string(), body.to_string());
    }

    pub(super) async fn recall(&self, message_id: &str) -> Option<String> {
        self.sent.lock().await.get(message_id).cloned()
    }

    pub(super) async fn remember_group(&self, master_key: &[u8]) -> String {
        self.groups.lock().await.remember(master_key)
    }

    pub(super) async fn group_key(&self, id: &str) -> Option<[u8; 32]> {
        self.groups.lock().await.key(id)
    }

    fn bump_generation(&self) -> u64 {
        self.active.store(false, Ordering::SeqCst);
        self.generation.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Install a new cancel token and return it with this attempt's generation.
    pub(super) fn begin_attempt(&self) -> (u64, Arc<tokio::sync::Notify>) {
        let attempt = AttemptCancel::new();
        let wake = attempt.handle();
        *self.cancel.lock().expect("cancel") = attempt;
        let token = self.bump_generation();
        (token, wake)
    }

    /// Cancel only the token of the current attempt.
    pub(super) fn cancel_attempt(&self) -> u64 {
        let next = self.bump_generation();
        self.cancel.lock().expect("cancel").cancel();
        next
    }

    pub(super) fn mark_active(&self) {
        self.active.store(true, Ordering::SeqCst);
    }

    pub(super) fn is_active(&self) -> bool {
        self.active.load(Ordering::SeqCst)
    }

    pub(super) fn generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    fn is_current(&self, token: u64) -> bool {
        self.generation.load(Ordering::SeqCst) == token
    }

    pub(super) fn set_viewed(&self, conversation_id: Option<String>) {
        *self.viewed.lock().expect("viewed") = conversation_id;
    }

    fn viewed(&self) -> Option<String> {
        self.viewed.lock().expect("viewed").clone()
    }

    pub(super) fn submit(&self, message: Outbound) -> bool {
        self.enqueue(WorkerJob::Send(message))
    }

    pub(super) fn request_older(
        &self,
        conversation_id: String,
        before_message_id: String,
        store_cursor: Option<u64>,
    ) -> bool {
        self.enqueue(WorkerJob::Older {
            conversation_id,
            before_message_id,
            store_cursor,
        })
    }

    pub(super) fn request_refresh(&self) -> bool {
        self.enqueue(WorkerJob::Refresh)
    }

    /// Queue the download of the audio `file_id`. `false`: no worker runs.
    pub(super) fn request_voice(&self, file_id: i32) -> bool {
        self.enqueue(WorkerJob::Voice(file_id))
    }

    /// Queue the download of the video `file_id`. `false`: no worker runs.
    pub(super) fn request_video(&self, file_id: i32) -> bool {
        self.enqueue(WorkerJob::Video(file_id))
    }

    /// Queue a reaction of this account. `false`: no worker runs.
    pub(super) fn request_react(
        &self,
        conversation_id: String,
        message_id: String,
        emoji: String,
        add: bool,
    ) -> bool {
        self.enqueue(WorkerJob::React {
            conversation_id,
            message_id,
            emoji,
            add,
        })
    }

    /// Queue the delete of an own message for everyone. `false`: no worker
    /// runs.
    pub(super) fn request_delete(&self, conversation_id: String, message_id: String) -> bool {
        self.enqueue(WorkerJob::Delete {
            conversation_id,
            message_id,
        })
    }

    /// Queue the request to Signal to remove this device. `false`: no
    /// worker reads jobs, so nothing can ask Signal.
    pub(super) fn request_unlink(&self, done: tokio::sync::oneshot::Sender<bool>) -> bool {
        self.enqueue(WorkerJob::Unlink(done))
    }

    pub(super) fn media(&self) -> &super::media::MediaBook {
        &self.media
    }

    /// Queue a clear for the chat just opened or left.
    /// The job stores that id for the worker.
    pub(super) fn request_viewed(&self, conversation_id: Option<String>) -> bool {
        self.enqueue(WorkerJob::Viewed(conversation_id))
    }

    /// Photos of a chat that is not open download by themselves, or wait
    /// until the chat opens.
    pub(super) fn set_auto_download(&self, on: bool) {
        self.auto_download.store(on, Ordering::SeqCst);
    }

    fn auto_download(&self) -> bool {
        self.auto_download.load(Ordering::SeqCst)
    }

    fn pictures(&self) -> std::sync::MutexGuard<'_, PictureAsks> {
        self.pictures
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The app shows this chat. With no link now, the next link gets its
    /// picture.
    pub(super) fn chat_shown(&self, conversation_id: String) {
        if self.pictures().show(conversation_id) {
            self.enqueue(WorkerJob::Pictures);
        }
    }

    /// Queue a clear of the unread count of one chat.
    pub(super) fn request_mark_read(&self, conversation_id: String) -> bool {
        self.enqueue(WorkerJob::MarkRead(conversation_id))
    }

    #[cfg(test)]
    pub(super) fn install_jobs_for_test(&self) -> mpsc::UnboundedReceiver<WorkerJob> {
        let (tx, rx) = mpsc::unbounded_channel();
        *self.outbound.lock().expect("outbound") = Some(tx);
        rx
    }

    fn enqueue(&self, job: WorkerJob) -> bool {
        self.outbound
            .lock()
            .expect("outbound")
            .as_ref()
            .is_some_and(|tx| tx.send(job).is_ok())
    }

    pub(super) fn shutdown(&self) {
        self.active.store(false, Ordering::SeqCst);
        *self.outbound.lock().expect("outbound") = None;
    }
}

pub(super) async fn run(
    session: Arc<Session>,
    token: u64,
    wake: Arc<tokio::sync::Notify>,
    events: EventTx,
    resume_only: bool,
) {
    // No session file and no pending link file: do not create one, and do
    // not start a QR link. A crash can leave only the pending file.
    // [`run_linked`] places that file. This check does not open it.
    // Previous accounts under `retained/` still publish. The read does not
    // create a session file, and it does not start a link.
    let end =
        if let Some(end) = resume_end_without_store(resume_only, default_session_file_present()) {
            session.active.store(false, Ordering::SeqCst);
            if session.is_current(token)
                && let Ok(store_path) = signal_session_path()
            {
                // The session is still here, so the first page can stash its
                // store cursor. This publish does not open the live store.
                let _ = publish_retained_for_session(
                    &session,
                    token,
                    &store_path,
                    &events,
                    false,
                    LiveAccount::Known(None),
                )
                .await;
            }
            end
        } else {
            run_linked(
                Arc::clone(&session),
                token,
                wake,
                events.clone(),
                resume_only,
            )
            .await
        };
    let end = if session.is_current(token) {
        end
    } else {
        LinkedEnd::Superseded
    };
    publish_link_end(&events, end);
}

/// `AccountEnded` only when the phone removed this device. A worker stop is
/// `Unlinked`. Cancel and shutdown emit nothing here.
fn publish_link_end(events: &EventTx, end: LinkedEnd) {
    if let LinkedEnd::DeviceRemoved = end {
        emit_status(
            events,
            ProtocolId::Signal,
            AdapterStatus::Error,
            thinwire_protocol::SIGNAL_DEVICE_REMOVED,
        );
        let _ = events.send(AdapterEvent::AccountEnded {
            protocol: ProtocolId::Signal,
        });
    }
    if let LinkedEnd::KeychainDenied { saved } = end {
        // A store file is a linked account. Mark it before the denial so
        // the row stays linked and shows Retry, not Link.
        if saved {
            emit_account(events, ProtocolId::Signal, AccountState::Linked);
        }
        let _ = events.send(AdapterEvent::StoreAccess {
            protocol: ProtocolId::Signal,
            reason: thinwire_protocol::StoreAccessReason::KeychainDenied,
        });
    }
    if let LinkedEnd::WrongKey = end {
        let _ = events.send(AdapterEvent::StoreAccess {
            protocol: ProtocolId::Signal,
            reason: thinwire_protocol::StoreAccessReason::WrongKey,
        });
    }
    // The files stayed. This is not a wrong key, and the account stays linked.
    if let LinkedEnd::MoveFailed = end {
        fail(events, thinwire_protocol::signal_key_wrong_kept());
    }
    // A wrong key moved the store files aside. The account is not linked.
    if matches!(
        end,
        LinkedEnd::DeviceRemoved | LinkedEnd::Stopped | LinkedEnd::WrongKey
    ) {
        emit_account(events, ProtocolId::Signal, AccountState::Unlinked);
    }
}

/// The first unauthorized open. The account row shows the check at once.
/// Keys stay. The UI thread does not wait on this send.
fn publish_link_check(events: &EventTx) {
    emit_status(
        events,
        ProtocolId::Signal,
        AdapterStatus::Connecting,
        thinwire_protocol::SIGNAL_LINK_CHECK,
    );
}

/// The confirm open succeeded. The row returns to the linked line.
fn publish_link_ready(events: &EventTx) {
    emit_account(events, ProtocolId::Signal, AccountState::Linked);
    emit_status(
        events,
        ProtocolId::Signal,
        AdapterStatus::Ready,
        LINKED_READY,
    );
}

/// Signal rejected this device on the receive open.
///
/// Pinned libsignal-service maps both HTTP 401 and HTTP 403 to
/// `ServiceError::Unauthorized` in `baseline_decode`, which is what the
/// receive websocket uses. Linking and account registration map 403 onto
/// other variants. Those responses are not this open. A timeout or a 5xx
/// is a different error and reconnects without touching the store.
///
/// One unauthorized open is not enough to call this device removed.
/// [`classify_open`] returns [`OpenStop::Confirm`]. The worker waits the
/// first reconnect backoff ([`confirm_wait`]), then opens the stream once
/// more. Only a second consecutive unauthorized open is removal. A
/// successful open, or any other error, clears that mark. The removal path
/// deletes identity keys, the sender certificate, and the master key, and
/// those rows cannot be put back.
fn device_removed<E: std::error::Error>(error: &presage::Error<E>) -> bool {
    matches!(
        error,
        presage::Error::ServiceError(
            presage::libsignal_service::prelude::ServiceError::Unauthorized
        )
    )
}

/// How the next begin opens this store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StoreLink {
    /// The store still has a registration, so the begin loads it.
    Existing,
    /// No registration, so the begin calls `link_new`.
    New,
}

fn store_link(registered: bool) -> StoreLink {
    if registered {
        StoreLink::Existing
    } else {
        StoreLink::New
    }
}

/// What a helper start does with the store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LaunchOpen {
    /// The store has a registration. Load it. No new QR.
    Existing,
    /// The user started a link and the store has no registration.
    Provision,
    /// A remembered notice, and the store has no registration. Stay idle.
    ///
    /// [`recover_pending_link`] runs first. A finished pending link is
    /// already the registration by the time this arm is chosen.
    Idle,
}

fn launch_open(registered: bool, resume_only: bool) -> LaunchOpen {
    match (store_link(registered), resume_only) {
        (StoreLink::Existing, _) => LaunchOpen::Existing,
        (StoreLink::New, false) => LaunchOpen::Provision,
        (StoreLink::New, true) => LaunchOpen::Idle,
    }
}

/// `true` when the default session folder already has a store file.
///
/// `session.sqlite` is the open store. A crash after the old file moves
/// aside can leave only `session.sqlite.pending`. [`adopt_pending_store`]
/// places that file when it has a registration. An unfinished file stays.
/// This check does not open it.
fn default_session_file_present() -> bool {
    signal_session_path().is_ok_and(|dir| session_store_present(&dir))
}

/// `true` when this folder has `session.sqlite` or `session.sqlite.pending`.
///
/// The check is the file name on disk. It does not open either file.
fn session_store_present(dir: &Path) -> bool {
    sqlite_store_path(dir).is_file() || pending_store_path(dir).is_file()
}

/// `Some(Absent)` when a resume launch has no store file.
///
/// A link the user starts still runs when both files are missing. That
/// launch creates the store. Resume does not.
fn resume_end_without_store(resume_only: bool, store_present: bool) -> Option<LinkedEnd> {
    if resume_only && !store_present {
        Some(LinkedEnd::Absent)
    } else {
        None
    }
}

/// Drop the registration Signal rejected, and the identity rows that belong
/// to it. The next begin then takes [`StoreLink::New`].
///
/// Registration and chat history share one sqlite file. `clear_registration`
/// deletes the `registration` kv row (`is_registered` reads that row) and the
/// protocol tables (`sessions`, `identities`, prekeys, `sender_keys`).
/// [`presage::store::Store::clear`] deletes the rest of `kv`: this device's
/// identity key pairs, sender certificate, master key, and account entropy
/// pool. Contacts, groups, and `thread_messages` stay through this wipe.
/// The ACI is read first and written to [`PRIOR_ACI_KEY`] after the wipe.
/// [`presage::store::Store::clear`] deletes every `kv` row, so the copy has
/// to follow that delete. [`separate_previous_account`] reads it on the next
/// link.
/// The same ACI keeps this file, including contacts, groups, messages, and
/// profiles. A different ACI moves this file aside and opens a new store, so
/// [`publish_chats`] reads the new account only.
/// [`publish_retained_accounts`] reads the moved file and shows it as a
/// read-only account row. When the ACI copy cannot be
/// written, the rows stay in this file. The next link treats that file as a
/// different account: it moves the file aside and opens a new store.
///
/// Returns `false` when a delete fails. Each failed delete is an error log.
/// The account still ends. [`LinkedEnd::Stopped`] emits `Unlinked` with no
/// device-removed flag, and the shell then ends the session: the open chat
/// and its history leave the inbox. The phone already rejected this device.
/// Ending the account is what keeps them. When this returns `false` and the
/// store is still registered, [`run_linked`] logs
/// [`REJECTED_REGISTRATION_STILL_LOADABLE`]. The next begin loads that row
/// and can reach this delete again.
#[must_use]
async fn forget_rejected_registration(store: &mut SqliteStore, url: &str) -> bool {
    let prior = registration_aci(store).await;
    let carried = if prior.is_none() {
        read_prior_aci(url).await.ok().flatten()
    } else {
        None
    };
    let registration = store.clear_registration().await;
    let keys = presage::store::Store::clear(store).await;
    if let Err(error) = &registration {
        tracing::error!(%error, "{msg}", msg = CLEAR_REGISTRATION_FAILED);
    }
    if let Err(error) = &keys {
        tracing::error!(%error, "{msg}", msg = CLEAR_KEYS_FAILED);
    }
    if let Some(aci) = prior.or(carried) {
        remember_prior_aci(url, aci).await;
    }
    registration.is_ok() && keys.is_ok()
}

/// `kv` key for the ACI that owned the stored chats. It is written after the
/// key wipe and removed once the next link has been compared.
const PRIOR_ACI_KEY: &str = "thinwire_prior_aci";

const CLEAR_REGISTRATION_FAILED: &str = "signal could not clear the rejected registration";
const CLEAR_KEYS_FAILED: &str = "signal could not clear the rejected device keys";
const PRIOR_ACI_NOT_STORED: &str = "signal could not store the previous account id";
const PREVIOUS_STORE_NOT_SET_ASIDE: &str = "signal could not move the previous account store aside";
const PENDING_LINK_NOT_PLACED: &str =
    "signal could not place a link beside the previous account store";
const PENDING_LINK_NOT_READ: &str = "signal could not read a pending link";
const PENDING_LINK_LEFT: &str = "signal left a pending link for a different account";
const RETAINED_COPY_NOT_REMOVED: &str = "signal could not remove the previous copy of this account";

async fn registration_aci(store: &SqliteStore) -> Option<Uuid> {
    store
        .load_registration_data()
        .await
        .ok()
        .flatten()
        .map(|data| data.service_ids.aci)
}

/// Store `aci` for the next link. When the row cannot be written, the chats
/// stay. The next link has no ACI to match, so it moves this file aside and
/// opens a new store.
async fn remember_prior_aci(url: &str, aci: Uuid) {
    if write_prior_aci(url, aci).await {
        return;
    }
    tracing::error!("{}", PRIOR_ACI_NOT_STORED);
}

async fn open_signal_store(url: &str) -> Result<SqliteStore, ()> {
    let options = super::cipher::connect_options(url, true, false)?;
    SqliteStore::open_with_options(options, OnNewIdentity::Trust)
        .await
        .map_err(|_| ())
}

async fn open_kv_write(url: &str) -> Result<sqlx::SqlitePool, ()> {
    let options = super::cipher::connect_options(url, false, false)?;
    sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .map_err(|_| ())
}

async fn write_prior_aci(url: &str, aci: Uuid) -> bool {
    let Ok(pool) = open_kv_write(url).await else {
        return false;
    };
    let bytes = aci.into_bytes();
    let wrote = sqlx::query("INSERT OR REPLACE INTO kv (key, value) VALUES (?, ?)")
        .bind(PRIOR_ACI_KEY)
        .bind(bytes.as_slice())
        .execute(&pool)
        .await
        .is_ok();
    pool.close().await;
    wrote
}

async fn read_prior_aci(url: &str) -> Result<Option<Uuid>, ()> {
    let pool = open_kv_write(url).await?;
    let value: Result<Option<Vec<u8>>, ()> =
        sqlx::query_scalar("SELECT value FROM kv WHERE key = ?")
            .bind(PRIOR_ACI_KEY)
            .fetch_optional(&pool)
            .await
            .map_err(|_| ());
    pool.close().await;
    match value? {
        None => Ok(None),
        Some(bytes) => {
            let bytes: [u8; 16] = bytes.as_slice().try_into().map_err(|_| ())?;
            Ok(Some(Uuid::from_bytes(bytes)))
        }
    }
}

async fn delete_prior_aci(url: &str) -> bool {
    let Ok(pool) = open_kv_write(url).await else {
        return false;
    };
    let deleted = sqlx::query("DELETE FROM kv WHERE key = ?")
        .bind(PRIOR_ACI_KEY)
        .execute(&pool)
        .await
        .is_ok();
    pool.close().await;
    deleted
}

fn session_sqlite_url(session_dir: &Path) -> Result<String, ()> {
    path_url(&sqlite_store_path(session_dir))
}

fn pending_sqlite_url(session_dir: &Path) -> Result<String, ()> {
    path_url(&pending_store_path(session_dir))
}

fn path_url(path: &Path) -> Result<String, ()> {
    path.to_str().map(str::to_string).ok_or(())
}

/// `true` when this file holds contacts, groups, messages, or profiles.
async fn store_has_previous_content(url: &str) -> Result<bool, ()> {
    let pool = open_kv_write(url).await?;
    let count: Result<i64, ()> = sqlx::query_scalar(
        "SELECT \
            (SELECT COUNT(*) FROM contacts) \
            + (SELECT COUNT(*) FROM groups) \
            + (SELECT COUNT(*) FROM thread_messages) \
            + (SELECT COUNT(*) FROM profiles) \
            + (SELECT COUNT(*) FROM profile_keys) \
            + (SELECT COUNT(*) FROM threads) \
            + (SELECT COUNT(*) FROM sticker_packs)",
    )
    .fetch_one(&pool)
    .await
    .map_err(|_| ());
    pool.close().await;
    count.map(|count| count > 0)
}

async fn read_registration_aci(url: &str) -> Result<Option<Uuid>, ()> {
    let store = open_signal_store(url).await.map_err(|_| ())?;
    let aci = registration_aci(&store).await;
    store.close().await.ok();
    Ok(aci)
}

async fn checkpoint_sqlite(url: &str) -> Result<(), ()> {
    let pool = open_kv_write(url).await?;
    let ran = sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
        .fetch_optional(&pool)
        .await
        .is_ok();
    pool.close().await;
    if ran { Ok(()) } else { Err(()) }
}

/// Move `session.sqlite` to `retained/<aci>/session.sqlite`. The move is a
/// rename, so the rows stay in that file. `None` uses `retained/unstored`,
/// then `retained/unstored-2`, and so on. The ACI is a directory name. It is
/// not written to the log.
async fn park_previous_store(session_dir: &Path, aci: Option<Uuid>) -> Result<(), ()> {
    let url = session_sqlite_url(session_dir)?;
    let _ = checkpoint_sqlite(&url).await;
    let dir = session_dir.to_path_buf();
    tokio::task::spawn_blocking(move || park_sqlite_blocking(&dir, aci))
        .await
        .map_err(|_| ())?
}

/// When `session.sqlite` is missing and a finished pending link is present,
/// the pending file becomes `session.sqlite`.
///
/// A finished link has a registration. An unfinished file has none, so this
/// leaves that file. Resume does not create `session.sqlite` from it.
/// This does nothing when `session.sqlite` is already there.
/// [`recover_pending_link`] restores a retained store before this rename.
async fn adopt_pending_store(session_dir: &Path) -> Result<(), ()> {
    let pending = pending_store_path(session_dir);
    if sqlite_store_path(session_dir).exists() || !pending.exists() {
        return Ok(());
    }
    let url = path_url(&pending)?;
    match read_registration_aci(&url).await {
        Ok(Some(_)) => {}
        Ok(None) => return Ok(()),
        Err(()) => return Err(()),
    }
    let _ = checkpoint_sqlite(&url).await;
    let dir = session_dir.to_path_buf();
    tokio::task::spawn_blocking(move || adopt_pending_if_session_missing(&dir))
        .await
        .map_err(|_| ())?
}

/// Chats are in this file and the saved ACI is missing. Move the file aside
/// so the next open of `session.sqlite` is empty. Returns `true` when the
/// file moved.
async fn set_aside_store_without_aci(session_dir: &Path) -> Result<bool, ()> {
    let url = session_sqlite_url(session_dir)?;
    if read_prior_aci(&url).await?.is_some() {
        return Ok(false);
    }
    if !store_has_previous_content(&url).await? {
        return Ok(false);
    }
    park_previous_store(session_dir, None).await?;
    Ok(true)
}

/// Place a pending link a crash left behind, before the session file is opened.
///
/// The open account can already be parked, with the finished link still in
/// the pending file. The pending ACI goes through [`place_linked_store`], the
/// same placement a live relink uses. A retained store for that account moves
/// back, and the pending link merges into it. A later crash, once that store
/// is the session file again, merges the pending link when the account is the
/// same.
///
/// `session.sqlite` can also still be there with no registration. Resume
/// would open that file and stay idle, so the linked device stays offline.
/// This places that finished link the same way, including a retained store
/// for that number. A pending link for a different registered account stays
/// on disk. An unfinished pending file stays. A second call leaves the files
/// where the first call put them.
async fn recover_pending_link(session_dir: &Path) -> Result<(), ()> {
    if !pending_store_path(session_dir).exists() {
        return Ok(());
    }
    if !sqlite_store_path(session_dir).exists() {
        return separate_previous_account(session_dir).await;
    }
    let pending_url = pending_sqlite_url(session_dir)?;
    let linked = match read_registration_aci(&pending_url).await {
        Ok(Some(linked)) => linked,
        // An unfinished file stays. The next link removes it.
        Ok(None) => return Ok(()),
        Err(()) => {
            tracing::error!("{}", PENDING_LINK_NOT_READ);
            return Ok(());
        }
    };
    let session_url = session_sqlite_url(session_dir)?;
    let live = match read_registration_aci(&session_url).await {
        Ok(live) => live,
        Err(()) => {
            tracing::error!("{}", PENDING_LINK_NOT_READ);
            return Ok(());
        }
    };
    let prior = match read_prior_aci(&session_url).await {
        Ok(prior) => prior,
        Err(()) => {
            tracing::error!("{}", PENDING_LINK_NOT_READ);
            return Ok(());
        }
    };
    // The session file is this account, or it is the retained store moved
    // back before the merge. Fold the pending link in. A registered store
    // for a different account keeps its pending file.
    let same_account = live == Some(linked) || (live.is_none() && prior == Some(linked));
    if same_account {
        return merge_linked_account(session_dir, &session_url, &pending_url, linked).await;
    }
    // No registration, and the pending link finished. A crash between writing
    // that file and placing it leaves this shape. Place it the way a live
    // relink does. A remembered notice then loads the registration.
    if live.is_none() {
        return separate_previous_account(session_dir).await;
    }
    // The live store is a different account. The pending file stays.
    // The log has no account id.
    tracing::warn!("{}", PENDING_LINK_LEFT);
    Ok(())
}

/// Copy the pending link into the live store, then remove the pending file.
///
/// A retained copy of this account is folded in after that copy lands, and
/// the directory is removed. Rows already in the live store stay. The pending
/// file stays when the copy fails.
async fn merge_linked_account(
    session_dir: &Path,
    session_url: &str,
    pending_url: &str,
    linked: Uuid,
) -> Result<(), ()> {
    merge_pending_into_session(session_url, pending_url).await?;
    if remove_sqlite_files(&pending_store_path(session_dir)).is_err() {
        tracing::error!("{}", PENDING_LINK_NOT_PLACED);
    }
    absorb_retained_copy(session_dir, linked).await?;
    let _ = delete_prior_aci(session_url).await;
    Ok(())
}

/// Place a finished pending link into `session.sqlite`.
///
/// The pending file is the new account. `session.sqlite` is the previous
/// account when it holds chats. The same ACI copies the new link into
/// `session.sqlite` and leaves those chats there. A different ACI renames
/// `session.sqlite` to `retained/<aci>/session.sqlite` and writes a slot
/// file there. The pending file then becomes `session.sqlite`.
///
/// When the linked ACI already has a directory under `retained/`, that
/// directory moves back to `session.sqlite` and the pending link merges
/// into it. The history stays on the live row. It is not also a previous
/// account. No pending file means there is nothing to place.
/// Callers close both stores before this runs.
async fn separate_previous_account(session_dir: &Path) -> Result<(), ()> {
    if !pending_store_path(session_dir).exists() {
        return Ok(());
    }
    // A return below can delete the highest slot file. Remember that
    // number first, and fill a slot file a crash skipped. A later read
    // does not write either file.
    let dir = session_dir.to_path_buf();
    let repaired = tokio::task::spawn_blocking(move || repair_retained_slots(&dir))
        .await
        .map_err(|_| ())?;
    // A failed `repair_retained_slots` is only logged on purpose. A store
    // with no slot stays hidden until the next successful link.
    if repaired.is_err() {
        tracing::error!("{}", RETAINED_SLOT_NOT_STORED);
    }
    let session_file = sqlite_store_path(session_dir);
    if !session_file.exists() {
        let pending_url = pending_sqlite_url(session_dir)?;
        let Some(linked) = read_registration_aci(&pending_url).await? else {
            // No registration. The file is an unfinished link. Leave it.
            return Ok(());
        };
        return place_linked_store(session_dir, linked).await;
    }
    let pending_url = pending_sqlite_url(session_dir)?;
    let Some(linked) = read_registration_aci(&pending_url).await? else {
        tracing::error!("{}", PENDING_LINK_NOT_PLACED);
        return Err(());
    };
    let session_url = session_sqlite_url(session_dir)?;
    let prior = read_prior_aci(&session_url).await?;
    match prior {
        Some(previous) if previous == linked => {
            merge_linked_account(session_dir, &session_url, &pending_url, linked).await
        }
        Some(previous) => {
            park_previous_store(session_dir, Some(previous)).await?;
            place_linked_store(session_dir, linked).await
        }
        None => {
            // No saved ACI. Move the file aside even when it looks empty, so a
            // row outside the content check stays on disk. The pending file
            // then becomes the session store, unless this number already has
            // a retained store.
            if session_file.exists() {
                park_previous_store(session_dir, None).await?;
            }
            place_linked_store(session_dir, linked).await
        }
    }
}

/// Put the pending link into `session.sqlite`.
///
/// When `retained/<linked>/` exists, that file becomes `session.sqlite` and
/// the pending link merges into it. The old thread ids stay, so the history
/// stays readable. Otherwise the pending file itself becomes the session.
async fn place_linked_store(session_dir: &Path, linked: Uuid) -> Result<(), ()> {
    if restore_retained_account(session_dir, linked).await? {
        let session_url = session_sqlite_url(session_dir)?;
        let pending_url = pending_sqlite_url(session_dir)?;
        merge_linked_account(session_dir, &session_url, &pending_url, linked).await?;
        if !sqlite_store_path(session_dir).exists() {
            tracing::error!("{}", PREVIOUS_STORE_NOT_SET_ASIDE);
            return Err(());
        }
        return Ok(());
    }
    adopt_pending_store(session_dir).await?;
    if !sqlite_store_path(session_dir).exists() {
        tracing::error!("{}", PREVIOUS_STORE_NOT_SET_ASIDE);
        return Err(());
    }
    Ok(())
}

/// Copy every retained store for `aci` into the live session, then remove
/// those directories. The live store already holds this number. A copy
/// must not stay as a second row. `retained/<aci>-N` is included.
async fn absorb_retained_copy(session_dir: &Path, aci: Uuid) -> Result<(), ()> {
    let sources = retained_account_stores(session_dir, aci);
    if sources.is_empty() {
        return Ok(());
    }
    let session_url = session_sqlite_url(session_dir)?;
    for source in &sources {
        let source_url = path_url(source)?;
        let _ = checkpoint_sqlite(&source_url).await;
        merge_pending_into_session(&session_url, &source_url).await?;
    }
    let dir = session_dir.to_path_buf();
    let removed = tokio::task::spawn_blocking(move || remove_retained_dir(&dir, aci))
        .await
        .map_err(|_| ())?;
    if removed.is_err() {
        // The history is in the live store. Publish skips a directory whose
        // name is this account, including `<aci>-N`, so a leftover file is
        // not a second row.
        tracing::error!("{}", RETAINED_COPY_NOT_REMOVED);
    }
    Ok(())
}

/// Move a retained store for `aci` back to `session.sqlite`.
/// Returns `true` when a retained store was moved.
/// The session file must be absent. The slot file is removed with the directory.
///
/// A failed removal can leave `retained/<aci>/` in place. The next park
/// then uses `retained/<aci>-N`. This reads every such directory. The
/// newest store moves back. Any other copy is merged in. Every matching
/// directory is then removed, so the number is not also a previous account.
async fn restore_retained_account(session_dir: &Path, aci: Uuid) -> Result<bool, ()> {
    let stores = retained_account_stores(session_dir, aci);
    let Some(chosen) = preferred_retained_store(&stores, &aci.to_string()) else {
        return Ok(false);
    };
    if sqlite_store_path(session_dir).exists() {
        return Err(());
    }
    let url = path_url(&chosen)?;
    let _ = checkpoint_sqlite(&url).await;
    let extras: Vec<PathBuf> = stores.into_iter().filter(|path| path != &chosen).collect();
    for extra in &extras {
        let _ = checkpoint_sqlite(&path_url(extra)?).await;
    }
    let dir = session_dir.to_path_buf();
    let moving = chosen.clone();
    tokio::task::spawn_blocking(move || rename_sqlite_set(&moving, &sqlite_store_path(&dir)))
        .await
        .map_err(|_| ())??;
    let session_url = session_sqlite_url(session_dir)?;
    for extra in &extras {
        merge_pending_into_session(&session_url, &path_url(extra)?).await?;
    }
    let dir = session_dir.to_path_buf();
    // The sqlite file has moved. A leftover slot file does not publish.
    let _ = tokio::task::spawn_blocking(move || remove_retained_dir(&dir, aci))
        .await
        .map_err(|_| ())?;
    Ok(true)
}

async fn merge_pending_into_session(session_url: &str, pending_url: &str) -> Result<(), ()> {
    let pending_path = Path::new(pending_url);
    let escaped = sqlite_attach_path(pending_path)?;
    let pool = open_kv_write(session_url).await?;
    let merged = async {
        let mut conn = pool.acquire().await.map_err(|_| ())?;
        sqlx::query("PRAGMA foreign_keys = OFF")
            .execute(&mut *conn)
            .await
            .map_err(|_| ())?;
        // `escaped` doubles quotes in a path this process built. The table
        // names below come from this database and `table_name_ok` checks them.
        // The query holds the key text until it runs. This code does not log it.
        let mut key_sql = super::cipher::raw_key_sql()?;
        let mut keyed = format!("ATTACH DATABASE '{escaped}' AS pending KEY {key_sql}");
        wipe_secret(&mut key_sql);
        let statement = keyed.clone();
        let attached = sqlx::query(sqlx::AssertSqlSafe(statement))
            .execute(&mut *conn)
            .await
            .map(|_| ());
        wipe_secret(&mut keyed);
        attached.map_err(|_| ())?;
        let list_tables = "SELECT name FROM pending.sqlite_master \
            WHERE type = 'table' AND name NOT LIKE 'sqlite_%'";
        let tables: Vec<String> = sqlx::query_scalar(list_tables)
            .fetch_all(&mut *conn)
            .await
            .map_err(|_| ())?;
        for table in tables {
            // Migration bookkeeping is already in the session file.
            if table.starts_with('_') {
                continue;
            }
            if !table_name_ok(&table) {
                return Err(());
            }
            let copy =
                format!("INSERT OR IGNORE INTO \"{table}\" SELECT * FROM pending.\"{table}\"");
            sqlx::query(sqlx::AssertSqlSafe(copy))
                .execute(&mut *conn)
                .await
                .map_err(|_| ())?;
        }
        sqlx::query("DETACH DATABASE pending")
            .execute(&mut *conn)
            .await
            .map_err(|_| ())?;
        Ok(())
    }
    .await;
    pool.close().await;
    if merged.is_err() {
        tracing::error!("{}", PENDING_LINK_NOT_PLACED);
    }
    merged
}

fn wipe_secret(text: &mut String) {
    let width = text.len();
    text.clear();
    text.extend(std::iter::repeat_n('\0', width));
    text.clear();
}

fn sqlite_attach_path(path: &Path) -> Result<String, ()> {
    let text = path.to_str().ok_or(())?;
    Ok(text.replace('\\', "/").replace('\'', "''"))
}

fn table_name_ok(name: &str) -> bool {
    !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Drop a pending file that repeats the open account, or that never finished
/// linking. A pending file for another account stays on disk.
async fn discard_pending_scratch(session_dir: &Path, aci: Uuid) {
    let pending = pending_store_path(session_dir);
    if !pending.exists() {
        return;
    }
    let Ok(url) = path_url(&pending) else {
        return;
    };
    match read_registration_aci(&url).await {
        Ok(Some(pending_aci)) if pending_aci == aci => {
            let _ = remove_sqlite_files(&pending);
        }
        Ok(None) => {
            let _ = remove_sqlite_files(&pending);
        }
        Ok(Some(_)) | Err(()) => {}
    }
}

/// Open a manager for a store that has no registration.
///
/// A previous account stays in `session.sqlite` until this link has an ACI.
/// The link itself is written to [`pending_store_path`]. The same ACI then
/// keeps the previous file. A different ACI, or a missing saved ACI, moves
/// that file aside before [`publish_chats`].
async fn link_unregistered(
    events: &EventTx,
    session: &Session,
    token: u64,
    session_dir: &Path,
    store: SqliteStore,
    store_url: &str,
) -> Result<Manager<SqliteStore, Registered>, ()> {
    if pending_store_path(session_dir).exists() {
        let pending_aci = read_registration_aci(&pending_sqlite_url(session_dir)?).await?;
        if pending_aci.is_some() {
            store.close().await.ok();
            separate_previous_account(session_dir).await?;
            let opened = open_signal_store(store_url).await.map_err(|_| ())?;
            return Manager::load_registered(opened).await.map_err(|_| ());
        }
        if remove_sqlite_files(&pending_store_path(session_dir)).is_err() {
            tracing::error!("{}", PENDING_LINK_NOT_PLACED);
            return Err(());
        }
    }

    let prior = read_prior_aci(store_url).await?;
    let content = store_has_previous_content(store_url).await?;
    if prior.is_some() && content {
        store.close().await.ok();
        let pending = open_signal_store(&pending_sqlite_url(session_dir)?)
            .await
            .map_err(|_| ())?;
        let linked = link_new(events, session, token, pending).await?;
        linked.store().close().await.ok();
        drop(linked);
        separate_previous_account(session_dir).await?;
        let opened = open_signal_store(store_url).await.map_err(|_| ())?;
        return Manager::load_registered(opened).await.map_err(|_| ());
    }
    if prior.is_none() && content {
        store.close().await.ok();
        if !set_aside_store_without_aci(session_dir).await? {
            tracing::error!("{}", PREVIOUS_STORE_NOT_SET_ASIDE);
            return Err(());
        }
        let fresh = open_signal_store(store_url).await.map_err(|_| ())?;
        return link_new(events, session, token, fresh).await;
    }
    if prior.is_some() {
        let _ = delete_prior_aci(store_url).await;
    }
    link_new(events, session, token, store).await
}

/// The registration row survived a failed clear. The next begin loads it.
const REJECTED_REGISTRATION_STILL_LOADABLE: &str =
    "signal rejected registration is still loadable; the next begin can try the delete again";

/// `cleared` is the result of [`forget_rejected_registration`]. `registered`
/// is [`presage::store::StateStore::is_registered`] after that call.
fn note_if_rejected_registration_survived(cleared: bool, registered: bool) {
    if !cleared && registered {
        tracing::error!("{}", REJECTED_REGISTRATION_STILL_LOADABLE);
    }
}

/// `removal_seen` is the unauthorized open that is waiting for a confirm.
///
/// `still_current` is checked here. [`run_linked`] wipes the rejected
/// registration after this returns [`OpenStop::DeviceRemoved`]. A cancel
/// in that gap still runs the wipe. [`run`] then reports
/// [`LinkedEnd::Superseded`], so this worker emits no account event. That
/// emit is the same as a cancel that lands before the wipe.
fn classify_open<E: std::error::Error>(
    error: &presage::Error<E>,
    still_current: bool,
    receive: &mut ReceiveLoop,
    removal_seen: &mut bool,
) -> OpenStop {
    if !still_current {
        *removal_seen = false;
        return OpenStop::Superseded;
    }
    if device_removed(error) {
        if *removal_seen {
            return OpenStop::DeviceRemoved;
        }
        *removal_seen = true;
        return OpenStop::Confirm;
    }
    *removal_seen = false;
    match receive.on_open_failed(true) {
        StreamPoll::Reconnect { after } => OpenStop::Reconnect { after },
        StreamPoll::Stop | StreamPoll::Continue => OpenStop::Superseded,
    }
}

/// Open the registration after the resume guard.
///
/// [`run`] enters [`run_linked`] when this guard does not return
/// [`LinkedEnd::Absent`]. [`run_linked`] calls this function. It encrypts
/// the stores, places a pending link file, and starts a publish of
/// `retained/` beside the live store. It then loads the registration. It
/// stops before the receive loop. That loop opens a socket to Signal. The
/// retained publish is its own task, so a large or locked store does not
/// delay this open.
async fn open_linked_store(
    session: &Arc<Session>,
    token: u64,
    events: &EventTx,
    store_path: &Path,
    resume_only: bool,
) -> Result<Manager<SqliteStore, Registered>, LinkedEnd> {
    if let Some(end) = resume_end_without_store(resume_only, session_store_present(store_path)) {
        session.active.store(false, Ordering::SeqCst);
        return Err(end);
    }
    let Some(store_url) = sqlite_store_path(store_path).to_str().map(str::to_string) else {
        fail(events, STORE_FAILED);
        session.active.store(false, Ordering::SeqCst);
        return Err(LinkedEnd::Stopped);
    };
    // Encrypt the live store, the pending file, and every retained store
    // before any open. This runs off the UI thread. The row stays on
    // Connecting until this returns. A later open uses the same key.
    emit_status(
        events,
        ProtocolId::Signal,
        AdapterStatus::Connecting,
        "Opening the saved session.",
    );
    let protect_dir = store_path.to_path_buf();
    let protected =
        tokio::task::spawn_blocking(move || super::cipher::protect_session(&protect_dir)).await;
    match protected {
        Ok(Ok(())) => {}
        Ok(Err(super::cipher::ProtectFail::KeychainDenied)) => {
            session.active.store(false, Ordering::SeqCst);
            let saved = session_store_present(store_path);
            return Err(LinkedEnd::KeychainDenied { saved });
        }
        Ok(Err(super::cipher::ProtectFail::WrongKey)) => {
            session.active.store(false, Ordering::SeqCst);
            return Err(LinkedEnd::WrongKey);
        }
        Ok(Err(super::cipher::ProtectFail::NotMoved)) => {
            session.active.store(false, Ordering::SeqCst);
            return Err(LinkedEnd::MoveFailed);
        }
        Ok(Err(super::cipher::ProtectFail::NotSaved)) => {
            fail(events, thinwire_protocol::signal_key_not_saved());
            session.active.store(false, Ordering::SeqCst);
            return Err(LinkedEnd::Stopped);
        }
        Ok(Err(super::cipher::ProtectFail::EncryptFailed)) => {
            fail(events, thinwire_protocol::signal_encrypt_failed());
            session.active.store(false, Ordering::SeqCst);
            return Err(LinkedEnd::Stopped);
        }
        Err(_) => {
            fail(events, STORE_FAILED);
            session.active.store(false, Ordering::SeqCst);
            return Err(LinkedEnd::Stopped);
        }
    }
    // A crash can leave a finished link in the pending file, including when
    // only `session.sqlite.pending` is on disk. Restore `retained/<aci>/`
    // for that account before the pending file is renamed. A remembered
    // notice then loads that registration and does not stay idle.
    // The file check above is what lets resume reach this. It does
    // not open the pending file. The stores are already encrypted.
    if recover_pending_link(store_path).await.is_err() {
        fail(events, STORE_FAILED);
        session.active.store(false, Ordering::SeqCst);
        return Err(LinkedEnd::Stopped);
    }
    // Recovery left `session.sqlite.pending` as the only store file when no
    // retained store moved back. [`adopt_pending_store`] places that file
    // when it has a registration. It leaves an unfinished file.
    if adopt_pending_store(store_path).await.is_err() {
        fail(events, STORE_FAILED);
        session.active.store(false, Ordering::SeqCst);
        return Err(LinkedEnd::Stopped);
    }
    // Retained history is local. Start the publish beside the live open.
    // A large or locked store in `retained/` must not delay this open.
    // This task is not the UI thread. The publish task is not either.
    // `retire_live` stays false so a same-number inbox is not cleared
    // before the link knows the number. The task checks the session
    // token, so a newer session does not finish this publish.
    // The account id is read here. The publish task does not open the
    // live store, so the two opens do not share that file.
    let live = live_registration_aci(store_path).await;
    if !session.is_current(token) {
        session.active.store(false, Ordering::SeqCst);
        return Err(LinkedEnd::Stopped);
    }
    spawn_prelink_retained_publish(
        Arc::clone(session),
        token,
        store_path.to_path_buf(),
        events.clone(),
        live,
    );
    // Resume does not create a store. An unfinished pending file is not one.
    // The publish above still runs. This return does not open the live store.
    if resume_only && !sqlite_store_path(store_path).is_file() {
        session.active.store(false, Ordering::SeqCst);
        return Err(LinkedEnd::Absent);
    }
    let store = match open_signal_store(&store_url).await {
        Ok(store) => store,
        Err(_) => {
            fail(events, STORE_FAILED);
            session.active.store(false, Ordering::SeqCst);
            return Err(LinkedEnd::Stopped);
        }
    };
    if !resume_only && sled_session_present(store_path) && !store.is_registered().await {
        emit_status(
            events,
            ProtocolId::Signal,
            AdapterStatus::Connecting,
            SLED_RELINK,
        );
    }
    if !session.is_current(token) {
        session.active.store(false, Ordering::SeqCst);
        return Err(LinkedEnd::Stopped);
    }

    match launch_open(store.is_registered().await, resume_only) {
        LaunchOpen::Idle => {
            store.close().await.ok();
            session.active.store(false, Ordering::SeqCst);
            Err(LinkedEnd::Absent)
        }
        LaunchOpen::Existing => {
            let manager = match Manager::load_registered(store).await {
                Ok(manager) => manager,
                Err(_) => {
                    fail(events, LINK_FAILED);
                    session.active.store(false, Ordering::SeqCst);
                    return Err(LinkedEnd::Stopped);
                }
            };
            let aci = manager.registration_data().service_ids.aci;
            discard_pending_scratch(store_path, aci).await;
            Ok(manager)
        }
        LaunchOpen::Provision => {
            match link_unregistered(events, session, token, store_path, store, &store_url).await {
                Ok(manager) => Ok(manager),
                Err(()) => {
                    fail(events, LINK_FAILED);
                    session.active.store(false, Ordering::SeqCst);
                    Err(LinkedEnd::Stopped)
                }
            }
        }
    }
}

async fn run_linked(
    session: Arc<Session>,
    token: u64,
    wake: Arc<tokio::sync::Notify>,
    events: EventTx,
    resume_only: bool,
) -> LinkedEnd {
    if !session.is_current(token) {
        session.active.store(false, Ordering::SeqCst);
        return LinkedEnd::Stopped;
    }
    let Ok(path) = signal_session_path() else {
        fail(&events, DATA_DIR_MISSING);
        session.active.store(false, Ordering::SeqCst);
        return LinkedEnd::Stopped;
    };
    let dir = path.clone();
    let prepared = tokio::task::spawn_blocking(move || prepare_session_dir(&dir))
        .await
        .ok()
        .and_then(Result::ok);
    if prepared.is_none() || !session.is_current(token) {
        fail(&events, STORE_FAILED);
        session.active.store(false, Ordering::SeqCst);
        return LinkedEnd::Stopped;
    }
    let Ok(store_path) = signal_session_path() else {
        fail(&events, DATA_DIR_MISSING);
        session.active.store(false, Ordering::SeqCst);
        return LinkedEnd::Stopped;
    };
    // [`open_linked_store`] recovers a pending link, starts the retained
    // publish beside the live store, then loads the registration.
    let mut manager =
        match open_linked_store(&session, token, &events, &store_path, resume_only).await {
            Ok(manager) => manager,
            Err(end) => return end,
        };
    let Some(store_url) = sqlite_store_path(&store_path).to_str().map(str::to_string) else {
        fail(&events, STORE_FAILED);
        session.active.store(false, Ordering::SeqCst);
        return LinkedEnd::Stopped;
    };
    if !session.is_current(token) {
        session.active.store(false, Ordering::SeqCst);
        return LinkedEnd::Stopped;
    }
    emit_account(&events, ProtocolId::Signal, AccountState::Linked);
    // Once per link, before the receive loop. A reconnect in that loop does
    // not open `retained/` again. The next link in this process publishes
    // again, because that link can park another store.
    // A different number leaves the previous store under `retained/`.
    // Publish that history before the live chat list. The same number has
    // no retained store, so this does not add a row.
    // Fill a slot file a crash skipped. An older-page read does not.
    let repair_dir = store_path.clone();
    match tokio::task::spawn_blocking(move || repair_retained_slots(&repair_dir)).await {
        Ok(Ok(())) => {}
        _ => tracing::error!("{}", RETAINED_SLOT_NOT_STORED),
    }
    // Wait. `try_lock` would skip a store this link parked, and the
    // retire of the live chats. This wait is on the Signal worker.
    // The UI thread does not run it. The live open has returned.
    // The receive loop does not take this lock.
    let _ = publish_retained_for_session(
        &session,
        token,
        &store_path,
        &events,
        true,
        LiveAccount::Lookup,
    )
    .await;
    let mut rows = std::collections::HashMap::<String, Conversation>::new();
    let mut unread = std::collections::HashMap::<String, u32>::new();
    // The unread live messages of each chat, for a read on another device.
    let mut read_book = super::read_sync::ReadBook::default();
    // The chats that the user deleted on another device stay out of the list.
    let mut marks = read_deleted_chats(&store_url).await;
    // The ACI of this account names its own messages in reactions and quotes.
    let own_aci = manager.registration_data().service_ids.aci.to_string();
    let own_number = manager.registration_data().phone_number.to_string();
    let own = Own {
        aci: &own_aci,
        number: &own_number,
    };
    // The messages whose timer ended while the app was closed go first.
    let mut expiry = Expiry::default();
    if let Some(now) = unix_now_millis() {
        load_expiry(manager.store(), &store_url, &mut expiry, &own_aci, now).await;
        // A chat that opened before this link has no job in the queue.
        if let Some(viewed) = session.viewed() {
            expiry.read_chat(&viewed, u64::MAX, now);
        }
    }
    let marks_before = marks.clone();
    let (mut known, mut group_titles) = match publish_chats(
        &manager,
        session.as_ref(),
        &events,
        &mut rows,
        &unread,
        &mut marks,
    )
    .await
    {
        Ok(published) => published,
        Err(()) => {
            fail(&events, SYNC_FAILED);
            session.active.store(false, Ordering::SeqCst);
            return LinkedEnd::Stopped;
        }
    };
    if marks != marks_before {
        write_deleted_chats(&store_url, &marks).await;
    }
    session.pictures().new_link();
    start_avatar_fetches(&manager, &session, token, &events);
    let mut names = contact_names(&manager, &session).await;
    session.set_own_aci(own_aci.clone());
    emit_status(
        &events,
        ProtocolId::Signal,
        AdapterStatus::Ready,
        LINKED_READY,
    );

    let (tx, mut rx) = mpsc::unbounded_channel();
    *session.outbound.lock().expect("outbound") = Some(tx);
    start_shown_avatars(&manager, &session, token, &events);
    let mut receive = ReceiveLoop::new();
    let mut relink = Relink::new();
    let mut ended = LinkedEnd::Stopped;
    let mut removal_seen = false;
    while session.is_current(token) {
        let stream = match manager.receive_messages().await {
            Ok(stream) => {
                // The confirm open worked. The row drops the checking line.
                if removal_seen {
                    publish_link_ready(&events);
                }
                removal_seen = false;
                stream
            }
            Err(error) => match classify_open(
                &error,
                session.is_current(token),
                &mut receive,
                &mut removal_seen,
            ) {
                OpenStop::DeviceRemoved => {
                    let mut rejected = manager.store().clone();
                    let cleared = forget_rejected_registration(&mut rejected, &store_url).await;
                    note_if_rejected_registration_survived(cleared, rejected.is_registered().await);
                    ended = LinkedEnd::DeviceRemoved;
                    break;
                }
                // The next open decides. The row shows the check before the
                // wait, so the shell does not sit on the old line for that
                // second. This task waits. The UI thread only reads the event.
                // No disconnect line for this one try. Cancel during the wait
                // leaves this generation, so the worker does not open again.
                OpenStop::Confirm => {
                    publish_link_check(&events);
                    if !wait_before_confirm(session.as_ref(), token).await {
                        break;
                    }
                    continue;
                }
                OpenStop::Reconnect { after } => {
                    emit_account(&events, ProtocolId::Signal, AccountState::Linking);
                    emit_status(
                        &events,
                        ProtocolId::Signal,
                        AdapterStatus::Connecting,
                        DISCONNECTED,
                    );
                    if !wait_backoff(session.as_ref(), token, after).await {
                        break;
                    }
                    relink.note_end();
                    continue;
                }
                OpenStop::Superseded => break,
            },
        };
        if relink.on_stream() {
            names = contact_names(&manager, &session).await;
            publish_link_ready(&events);
        }
        let mut pending: Option<WorkerJob> = None;
        let mut reconnect_after = None;
        {
            let mut incoming = std::pin::pin!(stream);
            loop {
                // The changes of the last message or command.
                save_timers(&store_url, &mut expiry, false).await;
                if !session.is_current(token) {
                    break;
                }
                tokio::select! {
                    biased;
                    _ = wake.notified() => {
                        break;
                    }
                    command = rx.recv() => {
                        pending = command;
                        break;
                    }
                    () = until_due(expiry.next_due()) => {
                        let gone = expire_due(
                            manager.store(),
                            &events,
                            &mut expiry,
                            &names,
                            &group_titles,
                            &mut rows,
                            &unread,
                            &own_aci,
                            unix_now_millis().unwrap_or(0),
                        )
                        .await;
                        drop_media(&session, &gone);
                    }
                    item = incoming.next() => {
                        // `receive_messages` yields `Received`, not `Result`.
                        // Presage logs a mid-stream pipe `Err` (401 or 403
                        // included) and keeps the stream. A closed pipe is
                        // `None`, which reconnects; the next open classifies
                        // device removal.
                        match receive.on_item(item.is_none(), session.is_current(token)) {
                            StreamPoll::Continue => {
                                let storage_sync = matches!(
                                    &item,
                                    Some(Received::Content(content)) if asks_storage_sync(content)
                                );
                                if storage_sync {
                                    // The phone asks for a storage sync when its
                                    // contacts or its group list change. Presage
                                    // syncs the storage service before it yields
                                    // that message, and after a new link.
                                    // The chat list shows them now, not after a
                                    // restart.
                                    refresh_chat_list(
                                        &manager,
                                        session.as_ref(),
                                        &events,
                                        &mut rows,
                                        &unread,
                                        &mut known,
                                        &mut group_titles,
                                        &mut names,
                                        &mut marks,
                                        &store_url,
                                    )
                                    .await;
                                    thinwire_protocol::emit_chat_list_loaded(
                                        &events,
                                        ProtocolId::Signal,
                                    );
                                }
                                if let Some(Received::Content(content)) = item {
                                    if let Ok(Thread::Group(key)) = Thread::try_from(content.as_ref())
                                    {
                                        session.remember_group(&key).await;
                                    }
                                    remember_group_title(
                                        &manager,
                                        content.as_ref(),
                                        &mut group_titles,
                                    )
                                    .await;
                                    let viewed = session.viewed();
                                    let now = unix_now_millis().unwrap_or(0);
                                    emit_reaction(&events, &session, content.as_ref(), &names);
                                    let mut deleted = apply_delete_for_me(
                                        manager.store(),
                                        &events,
                                        content.as_ref(),
                                        &mut marks,
                                        own,
                                        now,
                                    )
                                    .await;
                                    deleted.removed.extend(emit_remote_delete(
                                        &events,
                                        content.as_ref(),
                                        &own_aci,
                                    ));
                                    let mut gone = std::mem::take(&mut deleted.gone);
                                    for removed in &deleted.removed {
                                        gone.extend(rows_of(&removed.messages, &own_aci));
                                        after_removed(
                                            manager.store(),
                                            &events,
                                            removed,
                                            &mut read_book,
                                            &names,
                                            &group_titles,
                                            &mut rows,
                                            &mut unread,
                                        )
                                        .await;
                                    }
                                    for id in &gone {
                                        expiry.forget(id);
                                    }
                                    drop_media(&session, &gone);
                                    for chat in &deleted.chats {
                                        forget_chat(
                                            &session,
                                            chat,
                                            &mut rows,
                                            &mut unread,
                                            &mut known,
                                            &mut read_book,
                                            &mut expiry,
                                        );
                                    }
                                    if deleted.marks_changed {
                                        write_deleted_chats(&store_url, &marks).await;
                                    }
                                    start_read_timers(&mut expiry, content.as_ref(), &read_book, now);
                                    apply_read_sync(
                                        &events,
                                        content.as_ref(),
                                        &mut read_book,
                                        &mut unread,
                                        &mut rows,
                                    );
                                    let chat = live_chat_id(content.as_ref());
                                    let before = chat
                                        .as_deref()
                                        .and_then(|chat| unread.get(chat).copied())
                                        .unwrap_or(0);
                                    let shown = emit_incoming(
                                        &events,
                                        content.as_ref(),
                                        &names,
                                        &group_titles,
                                        &mut known,
                                        &mut unread,
                                        viewed.as_deref(),
                                        &mut rows,
                                        Some(session.media()),
                                    );
                                    track_live(&mut expiry, content.as_ref(), viewed.as_deref(), now);
                                    // A new message brings a deleted chat back.
                                    if shown
                                        && let Some(chat) = chat.as_deref()
                                        && marks.unmark(chat)
                                    {
                                        write_deleted_chats(&store_url, &marks).await;
                                    }
                                    if let Some(chat) = chat.as_deref() {
                                        note_unread(
                                            &mut read_book,
                                            content.as_ref(),
                                            chat,
                                            before,
                                            unread.get(chat).copied().unwrap_or(0),
                                        );
                                    }
                                    start_sender_lookup(
                                        &manager,
                                        &session,
                                        token,
                                        content.as_ref(),
                                        &own_aci,
                                        &names,
                                    );
                                    // A photo of the open chat downloads now.
                                    // With the automatic download on, the
                                    // photos of every chat do.
                                    if session.auto_download() {
                                        for chat in session.media().waiting_chats() {
                                            start_photo_downloads(&manager, &session, token, &events, &chat);
                                        }
                                    } else if let Some(viewed) = viewed.as_deref() {
                                        start_photo_downloads(&manager, &session, token, &events, viewed);
                                    }
                                }
                            }
                            StreamPoll::Reconnect { after } => {
                                reconnect_after = Some(after);
                                break;
                            }
                            StreamPoll::Stop => break,
                        }
                    }
                }
            }
        }
        if let Some(after) = reconnect_after {
            emit_account(&events, ProtocolId::Signal, AccountState::Linking);
            emit_status(
                &events,
                ProtocolId::Signal,
                AdapterStatus::Connecting,
                DISCONNECTED,
            );
            if !wait_backoff(session.as_ref(), token, after).await {
                break;
            }
            relink.note_end();
            continue;
        }
        match pending {
            Some(WorkerJob::Send(outbound)) => {
                let request = outbound.request;
                let conversation_id = outbound.conversation_id.clone();
                // A previous number is read-only. Do not send, and do not
                // open an error for the live account.
                if signal_retained_slot(&conversation_id).is_some() {
                    thinwire_protocol::emit_send_rejected(
                        &events,
                        ProtocolId::Signal,
                        conversation_id,
                        request,
                    );
                    continue;
                }
                let sent = send_text(
                    &mut manager,
                    &session,
                    &outbound,
                    &events,
                    &names,
                    &group_titles,
                    &mut rows,
                    &mut unread,
                )
                .await;
                if let Ok(millis) = sent {
                    track_own_send(
                        &manager,
                        &session,
                        &mut expiry,
                        &conversation_id,
                        &own_aci,
                        millis,
                    )
                    .await;
                    if marks.unmark(&conversation_id) {
                        write_deleted_chats(&store_url, &marks).await;
                    }
                } else {
                    thinwire_protocol::emit_send_rejected(
                        &events,
                        ProtocolId::Signal,
                        conversation_id,
                        request,
                    );
                    fail(&events, SEND_FAILED);
                }
            }
            Some(WorkerJob::Older {
                conversation_id,
                before_message_id,
                store_cursor,
            }) => {
                if signal_retained_slot(&conversation_id).is_some() {
                    // The retained store is not the live manager. Page it
                    // here. A send to this id is rejected above.
                    load_retained_older_page(
                        &store_path,
                        &events,
                        &conversation_id,
                        &before_message_id,
                        store_cursor,
                    )
                    .await;
                } else {
                    load_older_page(
                        &manager,
                        session.as_ref(),
                        &events,
                        &names,
                        &group_titles,
                        &conversation_id,
                        &before_message_id,
                        store_cursor,
                        &mut rows,
                    )
                    .await;
                    start_photo_downloads(&manager, &session, token, &events, &conversation_id);
                }
            }
            Some(WorkerJob::Refresh) => {
                refresh_chat_list(
                    &manager,
                    session.as_ref(),
                    &events,
                    &mut rows,
                    &unread,
                    &mut known,
                    &mut group_titles,
                    &mut names,
                    &mut marks,
                    &store_url,
                )
                .await;
                if let Some(viewed) = session.viewed() {
                    start_photo_downloads(&manager, &session, token, &events, &viewed);
                }
                thinwire_protocol::emit_chat_list_loaded(&events, ProtocolId::Signal);
            }
            Some(WorkerJob::Viewed(conversation_id)) => {
                // The photos of the chat the user opened download now.
                if let Some(id) = conversation_id.as_deref() {
                    start_photo_downloads(&manager, &session, token, &events, id);
                }
                if let Some(id) = conversation_id.as_deref() {
                    read_book.clear(id);
                    expiry.read_chat(id, u64::MAX, unix_now_millis().unwrap_or(0));
                }
                clear_viewed(&events, &mut unread, &mut rows, conversation_id);
            }
            Some(WorkerJob::MarkRead(conversation_id)) => {
                read_book.clear(&conversation_id);
                expiry.read_chat(&conversation_id, u64::MAX, unix_now_millis().unwrap_or(0));
                clear_viewed(&events, &mut unread, &mut rows, Some(conversation_id));
            }
            Some(WorkerJob::Pictures) => {
                start_shown_avatars(&manager, &session, token, &events);
            }
            Some(WorkerJob::React {
                conversation_id,
                message_id,
                emoji,
                add,
            }) => {
                let Some((millis, author)) = super::react::target_of(&message_id) else {
                    command_failed(&events, &conversation_id, REACT_FAILED);
                    continue;
                };
                let author = author.unwrap_or(&own_aci).to_string();
                let reaction = presage::libsignal_service::proto::data_message::Reaction {
                    emoji: Some(emoji.clone()),
                    remove: Some(!add),
                    target_author_aci: Some(author),
                    target_sent_timestamp: Some(millis),
                    ..Default::default()
                };
                let data = DataMessage {
                    reaction: Some(reaction),
                    ..Default::default()
                };
                if send_data(&mut manager, &session, &conversation_id, data)
                    .await
                    .is_ok()
                {
                    let reactions = session.with_reactions(|_, book| {
                        book.apply(&message_id, super::react::ME, &emoji, !add, &names)
                    });
                    let _ = events.send(AdapterEvent::MessageReactions {
                        protocol: ProtocolId::Signal,
                        conversation_id,
                        message_id,
                        reactions,
                    });
                } else {
                    command_failed(&events, &conversation_id, REACT_FAILED);
                }
            }
            Some(WorkerJob::Delete {
                conversation_id,
                message_id,
            }) => {
                let Some((millis, _)) = super::react::target_of(&message_id) else {
                    command_failed(&events, &conversation_id, DELETE_FAILED);
                    continue;
                };
                let data = DataMessage {
                    delete: Some(presage::libsignal_service::proto::data_message::Delete {
                        target_sent_timestamp: Some(millis),
                    }),
                    ..Default::default()
                };
                if send_data(&mut manager, &session, &conversation_id, data)
                    .await
                    .is_ok()
                {
                    let _ = events.send(AdapterEvent::MessagesRemoved {
                        protocol: ProtocolId::Signal,
                        conversation_id,
                        message_ids: vec![message_id],
                    });
                } else {
                    command_failed(&events, &conversation_id, DELETE_FAILED);
                }
            }
            Some(WorkerJob::Voice(file_id)) => {
                download_voice(&manager, &session, token, &events, file_id);
            }
            Some(WorkerJob::Video(file_id)) => {
                download_video(&manager, &session, token, &events, file_id);
            }
            Some(WorkerJob::Unlink(done)) => {
                // Presage sends the delete of this device on the identified
                // connection. The wait has a bound: the unlink of the user
                // must end with no network too.
                let asked = tokio::time::timeout(UNLINK_SELF_WAIT, manager.unlink_self()).await;
                let _ = done.send(matches!(asked, Ok(Ok(()))));
                // The owner ends this generation, deletes the session, and
                // sends `Unlinked`. No new receive open comes before that:
                // it would look like a device that the phone removed.
                ended = LinkedEnd::Superseded;
                break;
            }
            None => {}
        }
    }
    // An unlink deletes the store, so nothing goes into it now.
    if !matches!(ended, LinkedEnd::Superseded) {
        save_timers(&store_url, &mut expiry, false).await;
    }
    session.active.store(false, Ordering::SeqCst);
    *session.outbound.lock().expect("outbound") = None;
    ended
}

async fn link_new(
    events: &EventTx,
    session: &Session,
    token: u64,
    store: SqliteStore,
) -> Result<Manager<SqliteStore, Registered>, ()> {
    let (prov_tx, prov_rx) = futures::channel::oneshot::channel();
    let linking = Manager::link_secondary_device(
        store,
        SignalServers::Production,
        "thinwire".into(),
        prov_tx,
    );
    let show = async {
        match prov_rx.await {
            Ok(url) if session.is_current(token) => {
                let _ = events.send(AdapterEvent::SignalQr {
                    code: RedactedPairingSecret::new(url.to_string()),
                    generation: session.pairing(),
                });
                Ok(())
            }
            _ => Err(()),
        }
    };
    let (linked, shown) = tokio::join!(linking, show);
    shown?;
    linked.map_err(|_| ())
}

async fn contact_names(
    manager: &Manager<SqliteStore, Registered>,
    session: &Session,
) -> HashMap<String, String> {
    let mut names = person_names(manager.store()).await;
    session
        .lookups
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .fill(&mut names);
    names
}

/// The profile of one live sender in the store of the live account.
struct StoreSenderProfile {
    manager: Manager<SqliteStore, Registered>,
    uuid: Uuid,
    /// The profile key of the message, else the one of the store.
    key: Option<presage::libsignal_service::zkgroup::profiles::ProfileKey>,
}

impl super::names::SenderProfile for StoreSenderProfile {
    async fn stored_name(&mut self) -> Option<String> {
        let store = self.manager.store();
        let id = ServiceId::Aci(self.uuid.into());
        if let Ok(Some(contact)) = store.contact_by_id(&id).await {
            if !contact.name.trim().is_empty() {
                return Some(contact.name.trim().to_string());
            }
            if self.key.is_none() {
                self.key = contact_profile_key(store, &contact).await;
            }
        }
        if self.key.is_none() {
            self.key = store.profile_key(&id).await.ok().flatten();
        }
        let key = self.key?;
        let profile = store.profile(self.uuid, key).await.ok().flatten()?;
        profile_name_of(&profile)
    }

    async fn fetch_name(&mut self) -> Option<String> {
        let key = self.key?;
        let profile = self
            .manager
            .retrieve_profile_by_uuid(self.uuid, key)
            .await
            .ok()?;
        let name = profile_name_of(&profile)?;
        // The chat list reads a stored profile through the stored key.
        let mut store = self.manager.store().clone();
        let _ = store.upsert_profile_key(&self.uuid, key).await;
        Some(name)
    }
}

/// The ACI and the message profile key of an incoming data message from
/// another person. `None` for an own message or another body.
fn live_sender(
    content: &Content,
    own_aci: &str,
) -> Option<(
    Uuid,
    Option<presage::libsignal_service::zkgroup::profiles::ProfileKey>,
)> {
    use presage::libsignal_service::zkgroup::profiles::ProfileKey;
    let ContentBody::DataMessage(data) = &content.body else {
        return None;
    };
    let ServiceId::Aci(aci) = content.metadata.sender else {
        return None;
    };
    let uuid: Uuid = aci.into();
    if uuid.to_string() == own_aci {
        return None;
    }
    let key = data
        .profile_key
        .as_deref()
        .and_then(|bytes| <[u8; 32]>::try_from(bytes).ok())
        .map(ProfileKey::create);
    Some((uuid, key))
}

/// A live message from a person with no name starts one profile lookup
/// for that person in this run. The lookup runs beside the receive loop.
/// A found name refreshes the chat list, so the next rows show it. A
/// failed lookup is not tried again in this run.
fn start_sender_lookup(
    manager: &Manager<SqliteStore, Registered>,
    session: &Arc<Session>,
    token: u64,
    content: &Content,
    own_aci: &str,
    names: &HashMap<String, String>,
) {
    let Some((uuid, key)) = live_sender(content, own_aci) else {
        return;
    };
    let id = uuid.to_string();
    let claimed = session
        .lookups
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .claim(&id);
    if !claimed {
        return;
    }
    let shown = names.get(&id).cloned();
    let mut profile = StoreSenderProfile {
        manager: manager.clone(),
        uuid,
        key,
    };
    let session = Arc::clone(session);
    // `retrieve_profile_by_uuid` is not `Send`. The Signal worker runs on a
    // `LocalSet`, so this task stays on it.
    tokio::task::spawn_local(async move {
        let _permit = Arc::clone(&session.downloads).acquire_owned().await.ok();
        if !session.is_current(token) {
            return;
        }
        let Some(name) = super::names::look_up_sender(&mut profile, shown.as_deref()).await else {
            return;
        };
        session
            .lookups
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .record(id, name);
        if session.is_current(token) {
            session.request_refresh();
        }
    });
}

/// The known name of each contact of `store`: the contact name, else the
/// stored profile name, else the phone number (see
/// [`super::names::person_title`]). A contact with none of them is not in
/// the map, so the caller shows the short fallback.
async fn person_names(store: &SqliteStore) -> HashMap<String, String> {
    let mut names = HashMap::new();
    let Ok(contacts) = store.contacts().await else {
        return names;
    };
    for contact in contacts.flatten() {
        if let Some(name) = known_person_name(store, &contact).await {
            names.insert(contact.uuid.to_string(), name);
        }
    }
    names
}

async fn known_person_name(store: &SqliteStore, contact: &Contact) -> Option<String> {
    let id = contact.uuid.to_string();
    let profile = if contact.name.trim().is_empty() {
        stored_profile_name(store, contact).await
    } else {
        None
    };
    let phone = contact.phone_number.as_ref().map(ToString::to_string);
    let title =
        super::names::person_title(&contact.name, profile.as_deref(), phone.as_deref(), &id);
    (title != super::names::unknown_person(&id)).then_some(title)
}

/// The profile key of a contact: the one on the contact, else the one that
/// presage stored from a message of that person.
async fn contact_profile_key(
    store: &SqliteStore,
    contact: &Contact,
) -> Option<presage::libsignal_service::zkgroup::profiles::ProfileKey> {
    use presage::libsignal_service::zkgroup::profiles::ProfileKey;
    if let Ok(key) = <[u8; 32]>::try_from(contact.profile_key.as_slice()) {
        return Some(ProfileKey::create(key));
    }
    store
        .profile_key(&ServiceId::Aci(contact.uuid.into()))
        .await
        .ok()
        .flatten()
}

/// The profile name that presage keeps in the store. No network.
async fn stored_profile_name(store: &SqliteStore, contact: &Contact) -> Option<String> {
    let key = contact_profile_key(store, contact).await?;
    let profile = store.profile(contact.uuid, key).await.ok().flatten()?;
    profile_name_of(&profile)
}

fn profile_name_of(profile: &presage::libsignal_service::Profile) -> Option<String> {
    let name = profile.name.as_ref()?;
    super::names::profile_display_name(&name.given_name, name.family_name.as_deref())
}

/// Publish the chat list from the store again. The Refresh job and a
/// contacts sync from the phone use it.
#[allow(clippy::too_many_arguments)]
async fn refresh_chat_list(
    manager: &Manager<SqliteStore, Registered>,
    session: &Session,
    events: &EventTx,
    rows: &mut HashMap<String, Conversation>,
    unread: &HashMap<String, u32>,
    known: &mut HashSet<String>,
    group_titles: &mut HashMap<String, String>,
    names: &mut HashMap<String, String>,
    marks: &mut super::chat_delete::DeletedChats,
    store_url: &str,
) {
    let marks_before = marks.clone();
    let published = publish_chats(manager, session, events, rows, unread, marks).await;
    if *marks != marks_before {
        write_deleted_chats(store_url, marks).await;
    }
    match published {
        Ok((next_known, next_titles)) => {
            *known = next_known;
            *group_titles = next_titles;
            *names = contact_names(manager, session).await;
            // A one-to-one chat with no contact is not in the store list.
            // A name that a live lookup found renames its row here.
            for conversation in renamed_rows(rows, names) {
                emit_refreshed_row(events, rows, unread, conversation);
            }
        }
        Err(()) => fail(events, SYNC_FAILED),
    }
}

/// The one-to-one rows whose known name is not their title, with the name.
fn renamed_rows(
    rows: &HashMap<String, Conversation>,
    names: &HashMap<String, String>,
) -> Vec<Conversation> {
    rows.values()
        .filter(|row| !row.is_group)
        .filter_map(|row| {
            let name = names.get(&row.id).filter(|name| !name.trim().is_empty())?;
            (name != &row.title).then(|| Conversation {
                title: name.clone(),
                ..row.clone()
            })
        })
        .collect()
}

async fn publish_chats(
    manager: &Manager<SqliteStore, Registered>,
    session: &Session,
    events: &EventTx,
    rows: &mut HashMap<String, Conversation>,
    unread: &HashMap<String, u32>,
    marks: &mut super::chat_delete::DeletedChats,
) -> Result<(HashSet<String>, HashMap<String, String>), ()> {
    let mut known = HashSet::new();
    let mut group_titles = HashMap::new();
    let names = contact_names(manager, session).await;
    let history_before = unix_now_millis().map(initial_history_before);
    let history_url = history_store_url();
    let contacts = manager.store().contacts().await.map_err(|_| ())?;
    for contact in contacts.flatten() {
        let conversation = conversation_from_contact(&contact, &names);
        let chat_id = conversation.id.clone();
        let thread = Thread::Contact(ServiceId::Aci(contact.uuid.into()));
        if !keep_deleted_chat(manager.store(), events, marks, &chat_id, &thread).await {
            continue;
        }
        known.insert(chat_id.clone());
        emit_refreshed_row(events, rows, unread, conversation);
        let Some(before) = history_before else {
            continue;
        };
        let Some(url) = history_url.as_deref() else {
            continue;
        };
        let Ok(page) = fetch_history_page(manager.store(), url, &thread, before, None).await else {
            continue;
        };
        if let Some(cursor) = page.cursor {
            session.stash_history_resume(chat_id, cursor);
        }
        for message in &page.rows {
            emit_content(
                events,
                message,
                &names,
                &group_titles,
                rows,
                Some(unread),
                Some(session.media()),
            );
        }
        emit_page_reactions(events, session, &page.rows, &names);
    }
    let groups = manager.store().groups().await.map_err(|_| ())?;
    for group in groups.flatten() {
        let (key, group) = group;
        let conversation = conversation_from_group(&key, &group);
        let chat_id = conversation.id.clone();
        session.remember_group(&key).await;
        group_titles.insert(chat_id.clone(), conversation.title.clone());
        let thread = Thread::Group(key);
        if !keep_deleted_chat(manager.store(), events, marks, &chat_id, &thread).await {
            continue;
        }
        known.insert(chat_id.clone());
        emit_refreshed_row(events, rows, unread, conversation);
        let Some(before) = history_before else {
            continue;
        };
        let Some(url) = history_url.as_deref() else {
            continue;
        };
        let Ok(page) = fetch_history_page(manager.store(), url, &thread, before, None).await else {
            continue;
        };
        if let Some(cursor) = page.cursor {
            session.stash_history_resume(chat_id, cursor);
        }
        for message in &page.rows {
            emit_content(
                events,
                message,
                &names,
                &group_titles,
                rows,
                Some(unread),
                Some(session.media()),
            );
        }
        emit_page_reactions(events, session, &page.rows, &names);
    }
    Ok((known, group_titles))
}

const RETAINED_HISTORY_NOT_READ: &str = "signal could not read a previous account store";

/// Publish every store under `retained/` and retire the live copy.
/// Tests call this. The linked worker uses [`publish_retained_for_session`].
#[cfg(test)]
async fn publish_retained_accounts(session_dir: &Path, events: &EventTx) -> bool {
    publish_retained_stores(session_dir, events, true).await
}

/// The live account id for a retained publish.
enum LiveAccount {
    /// Open the live store and read the account id.
    Lookup,
    /// The caller already read it. Do not open the live store.
    Known(Option<Uuid>),
}

/// Start the pre-link retained publish. The caller does not wait.
/// The task checks `token` before it sends, so a newer session does not
/// finish this publish. It does not open the live store.
fn spawn_prelink_retained_publish(
    session: Arc<Session>,
    token: u64,
    store_path: PathBuf,
    events: EventTx,
    live: Option<Uuid>,
) {
    tokio::spawn(async move {
        #[cfg(test)]
        session.wait_prelink_hold().await;
        let _ = publish_retained_for_session(
            &session,
            token,
            &store_path,
            &events,
            false,
            LiveAccount::Known(live),
        )
        .await;
    });
}

/// Publish `retained/` for this session.
/// One publish runs at a time. A superseded session sends no settled line.
async fn publish_retained_for_session(
    session: &Arc<Session>,
    token: u64,
    session_dir: &Path,
    events: &EventTx,
    retire_live: bool,
    live: LiveAccount,
) -> bool {
    let _guard = session.retained_lock.lock().await;
    if !session.is_current(token) {
        return false;
    }
    let live = match live {
        LiveAccount::Lookup => live_registration_aci(session_dir).await,
        LiveAccount::Known(live) => live,
    };
    publish_retained_body(
        session_dir,
        events,
        retire_live,
        live,
        Some(session.as_ref()),
        token,
    )
    .await
}

/// Publish every store under `retained/` as a read-only account.
///
/// This path does not build a presage `Manager`. It does not sync, send,
/// or update keys. The directory name is an account id. It is not a slot,
/// and it is not written to the log. The slot is the count in the slot file,
/// written when the store was moved aside. A directory whose name is the
/// live account id is skipped, so that number is not also a previous-account
/// row.
/// Returns `true` when at least one previous account was published.
///
/// `retire_live` tells the core to drop the live chats. The publish that
/// runs before a link passes `false`. Each store sends its rows when that
/// store is open. The core keeps rows that this publish sends again.
/// A store that cannot be read keeps its slot. A missing store does not.
/// This path has no live session, so a first page does not stash a cursor.
/// Tests call it. A live session uses [`publish_retained_for_session`].
#[cfg(test)]
async fn publish_retained_stores(session_dir: &Path, events: &EventTx, retire_live: bool) -> bool {
    let live = live_registration_aci(session_dir).await;
    publish_retained_body(session_dir, events, retire_live, live, None, 0).await
}

async fn publish_retained_body(
    session_dir: &Path,
    events: &EventTx,
    retire_live: bool,
    live: Option<Uuid>,
    session: Option<&Session>,
    token: u64,
) -> bool {
    let current = || session.is_none_or(|session| session.is_current(token));
    if !current() {
        return false;
    }
    let _ = events.send(AdapterEvent::Status {
        protocol: ProtocolId::Signal,
        status: AdapterStatus::Ready,
        detail: SIGNAL_RETAINED_RESET.to_owned(),
    });
    // A directory with no store is not an account. Do not create the file.
    // The directory read is on this task. The UI thread does not open the store.
    log_missing_retained_stores(session_dir);
    let mut published = false;
    for (slot, dir) in retained_slots(session_dir) {
        if !current() {
            return false;
        }
        if retained_dir_is_live(&dir, live) {
            continue;
        }
        match publish_one_retained(slot, &dir, events, session).await {
            Ok(true) => published = true,
            Ok(false) => {}
            // The files stay on disk. Nothing is deleted. Tell the core to
            // keep this slot. A missing store is not in this loop, so settle
            // still drops it. No chat is published, so this account cannot send.
            Err(()) => {
                // The slot is a count. It is not an account id.
                // The user-facing sentence does not include it.
                tracing::error!(slot, "{}", RETAINED_HISTORY_NOT_READ);
                if !current() {
                    return false;
                }
                let _ = events.send(AdapterEvent::Status {
                    protocol: ProtocolId::Signal,
                    status: AdapterStatus::Error,
                    detail: signal_retained_unreadable_detail(slot),
                });
            }
        }
    }
    if !current() {
        return false;
    }
    if published && retire_live {
        let _ = events.send(AdapterEvent::Status {
            protocol: ProtocolId::Signal,
            status: AdapterStatus::Ready,
            detail: SIGNAL_PREVIOUS_ACCOUNT.to_owned(),
        });
    }
    let _ = events.send(AdapterEvent::Status {
        protocol: ProtocolId::Signal,
        status: AdapterStatus::Ready,
        detail: SIGNAL_RETAINED_SETTLED.to_owned(),
    });
    published
}

async fn live_registration_aci(session_dir: &Path) -> Option<Uuid> {
    if !sqlite_store_path(session_dir).is_file() {
        return None;
    }
    let url = session_sqlite_url(session_dir).ok()?;
    read_registration_aci(&url).await.ok().flatten()
}

/// A retained directory whose `session.sqlite` is missing.
/// One log line, with no account id. No row, and no new file.
fn log_missing_retained_stores(session_dir: &Path) {
    for dir in retained_dirs(session_dir) {
        if sqlite_store_path(&dir).is_file() {
            continue;
        }
        tracing::error!("{}", RETAINED_HISTORY_NOT_READ);
    }
}

/// `Ok(true)` when this store published at least one chat.
/// `Err(())` when the store is on disk and this read failed. The caller
/// keeps the slot. An empty store is `Ok(false)`.
/// `session` receives the first-page cursor of each chat.
async fn publish_one_retained(
    slot: u32,
    dir: &Path,
    events: &EventTx,
    session: Option<&Session>,
) -> Result<bool, ()> {
    let url = path_url(&sqlite_store_path(dir))?;
    let store = open_retained_store(&url).await?;
    let contacts = store.contacts().await.map_err(|_| ())?;
    let contact_list: Vec<Contact> = contacts.flatten().collect();
    let names = person_names(&store).await;
    let groups = store.groups().await.map_err(|_| ())?;
    let group_list: Vec<_> = groups.flatten().collect();
    if contact_list.is_empty() && group_list.is_empty() {
        store.close().await.ok();
        return Ok(false);
    }
    let mut group_titles = HashMap::new();
    for (key, group) in &group_list {
        let conversation = conversation_from_group(key, group);
        group_titles.insert(conversation.id.clone(), conversation.title.clone());
    }
    let mut rows = HashMap::new();
    let unread = HashMap::new();
    for contact in &contact_list {
        let mut conversation = conversation_from_contact(contact, &names);
        mark_retained_conversation(slot, &mut conversation);
        let chat_id = conversation.id.clone();
        emit_refreshed_row(events, &mut rows, &unread, conversation);
        let thread = Thread::Contact(ServiceId::Aci(contact.uuid.into()));
        let page = retained_history(&store, &url, &thread).await;
        stash_resume(session, &chat_id, page.cursor);
        for message in &page.rows {
            emit_retained_content(slot, events, message, &names, &group_titles, &mut rows);
        }
    }
    for (key, group) in &group_list {
        let mut conversation = conversation_from_group(key, group);
        mark_retained_conversation(slot, &mut conversation);
        let chat_id = conversation.id.clone();
        emit_refreshed_row(events, &mut rows, &unread, conversation);
        let thread = Thread::Group(*key);
        let page = retained_history(&store, &url, &thread).await;
        stash_resume(session, &chat_id, page.cursor);
        for message in &page.rows {
            emit_retained_content(slot, events, message, &names, &group_titles, &mut rows);
        }
    }
    store.close().await.ok();
    Ok(true)
}

fn mark_retained_conversation(slot: u32, conversation: &mut Conversation) {
    conversation.id = signal_retained_chat_id(slot, &conversation.id);
    conversation.writable = false;
}

fn emit_retained_content(
    slot: u32,
    events: &EventTx,
    content: &Content,
    names: &HashMap<String, String>,
    group_titles: &HashMap<String, String>,
    rows: &mut HashMap<String, Conversation>,
) {
    // The history of a previous number shows labels: no download.
    let Some((mut conversation, mut message)) = row_and_message(
        content,
        names,
        group_titles,
        thinwire_protocol::Arrival::History,
        None,
    ) else {
        return;
    };
    mark_retained_conversation(slot, &mut conversation);
    message.conversation_id.clone_from(&conversation.id);
    let unread = HashMap::new();
    emit_refreshed_row(events, rows, &unread, conversation);
    if message.sender_id.is_some() {
        // The people of a previous number are not the people of the live one.
        let mut person = sender_of(content, names);
        person.id = UserId::new(signal_retained_chat_id(slot, person.id.as_str()));
        message.sender_id = Some(person.id.clone());
        emit_user(events, ProtocolId::Signal, person);
    }
    emit_message(events, message);
}

fn stash_resume(
    session: Option<&Session>,
    chat_id: &str,
    cursor: Option<thinwire_protocol::HistoryStoreCursor>,
) {
    let (Some(session), Some(cursor)) = (session, cursor) else {
        return;
    };
    session.stash_history_resume(chat_id.to_string(), cursor);
}

/// The newest page of one thread in a previous account.
/// Older pages use the same read as the live chat list.
async fn retained_history(store: &SqliteStore, url: &str, thread: &Thread) -> HistoryPage {
    let Some(before) = unix_now_millis().map(initial_history_before) else {
        return HistoryPage::empty();
    };
    fetch_history_page(store, url, thread, before, None)
        .await
        .unwrap_or_else(|_| HistoryPage::empty())
}

/// One older page of a retained chat.
/// The timestamp query is read-only. This path does not build a presage
/// `Manager`. It does not sync, send, or update keys.
async fn load_retained_older_page(
    session_dir: &Path,
    events: &EventTx,
    conversation_id: &str,
    before_message_id: &str,
    store_cursor: Option<u64>,
) {
    let loaded = read_retained_older_page(
        session_dir,
        conversation_id,
        before_message_id,
        store_cursor,
    )
    .await;
    let (more, note, cursor) = match loaded {
        Ok((slot, page, names, titles)) => {
            let mut rows = HashMap::new();
            for message in &page.rows {
                emit_retained_content(slot, events, message, &names, &titles, &mut rows);
            }
            (page.more, None, page.cursor)
        }
        Err(()) => (true, Some(HISTORY_READ_FAILED), None),
    };
    let _ = events.send(AdapterEvent::OlderHistoryLoaded {
        protocol: ProtocolId::Signal,
        conversation_id: conversation_id.to_string(),
        before_message_id: before_message_id.to_string(),
        more,
        note: note.map(str::to_string),
        topic: None,
        store_cursor: cursor,
    });
}

async fn read_retained_older_page(
    session_dir: &Path,
    conversation_id: &str,
    before_message_id: &str,
    store_cursor: Option<u64>,
) -> Result<
    (
        u32,
        HistoryPage,
        HashMap<String, String>,
        HashMap<String, String>,
    ),
    (),
> {
    let slot = signal_retained_slot(conversation_id).ok_or(())?;
    let chat_id = signal_retained_chat(conversation_id).ok_or(())?;
    let before = store_cursor
        .or_else(|| thinwire_protocol::signal_store_millis(before_message_id))
        .ok_or(())?;
    let before_id = store_cursor.is_none().then_some(before_message_id);
    let dir = retained_dir_for_slot(session_dir, slot).ok_or(())?;
    let url = path_url(&sqlite_store_path(&dir))?;
    let store = open_retained_store(&url).await?;
    // The error type is named: aws-lc-rs adds more `From<()>` impls.
    let read: Result<_, ()> = async {
        let thread = thread_for_retained_chat(&store, chat_id).await.ok_or(())?;
        let names = retained_contact_names(&store).await;
        let titles = retained_group_titles(&store).await;
        let page = fetch_history_page(&store, &url, &thread, before, before_id).await?;
        Ok((page, names, titles))
    }
    .await;
    store.close().await.ok();
    let (page, names, titles) = read?;
    Ok((slot, page, names, titles))
}

async fn thread_for_retained_chat(store: &SqliteStore, chat_id: &str) -> Option<Thread> {
    if !super::group::is_group_id(chat_id) {
        return service_id_of(chat_id).map(Thread::Contact);
    }
    let groups = store.groups().await.ok()?;
    for group in groups.flatten() {
        if super::group::group_id(&group.0) == chat_id {
            return Some(Thread::Group(group.0));
        }
    }
    None
}

async fn retained_contact_names(store: &SqliteStore) -> HashMap<String, String> {
    person_names(store).await
}

async fn retained_group_titles(store: &SqliteStore) -> HashMap<String, String> {
    let mut titles = HashMap::new();
    let Ok(groups) = store.groups().await else {
        return titles;
    };
    for (key, group) in groups.flatten() {
        let conversation = conversation_from_group(&key, &group);
        titles.insert(conversation.id, conversation.title);
    }
    titles
}

/// Open a store under `retained/`.
///
/// A missing file is an error. This does not create an empty store.
/// The open uses the same session key as the live store. It does not
/// create a second key, and it does not open a plaintext file.
/// Presage exposes `open_with_options`, so the open uses
/// `create_if_missing(false)`. The file is also checked just before that
/// call. Presage has no read-only open, and this path does not build a
/// `Manager`. It does not sync, send, or update keys. The open sets WAL
/// mode and runs migrations, so `-wal` and `-shm` files can appear next to
/// an existing store. A failed open leaves the file in place.
/// History paging still reads timestamps through a read-only connection.
async fn open_retained_store(url: &str) -> Result<SqliteStore, ()> {
    if !Path::new(url).is_file() {
        return Err(());
    }
    let options = super::cipher::connect_options(url, false, false)?;
    SqliteStore::open_with_options(options, OnNewIdentity::Trust)
        .await
        .map_err(|_| ())
}

#[allow(
    clippy::too_many_arguments,
    reason = "one history page needs the store, the session, and the inbox maps"
)]
async fn load_older_page(
    manager: &Manager<SqliteStore, Registered>,
    session: &Session,
    events: &EventTx,
    names: &HashMap<String, String>,
    group_titles: &HashMap<String, String>,
    conversation_id: &str,
    before_message_id: &str,
    store_cursor: Option<u64>,
    rows: &mut HashMap<String, Conversation>,
) {
    let loaded = async {
        let before =
            store_cursor.or_else(|| thinwire_protocol::signal_store_millis(before_message_id))?;
        let before_id = store_cursor.is_none().then_some(before_message_id);
        let thread = thread_of(conversation_id, session.group_key(conversation_id).await)?;
        let url = history_store_url()?;
        fetch_history_page(manager.store(), &url, &thread, before, before_id)
            .await
            .ok()
    }
    .await;
    let (page, more, note, cursor) = older_page_outcome(loaded);
    for message in &page {
        emit_content(
            events,
            message,
            names,
            group_titles,
            rows,
            None,
            Some(session.media()),
        );
    }
    emit_page_reactions(events, session, &page, names);
    let _ = events.send(AdapterEvent::OlderHistoryLoaded {
        protocol: ProtocolId::Signal,
        conversation_id: conversation_id.to_string(),
        before_message_id: before_message_id.to_string(),
        more,
        note: note.map(str::to_string),
        topic: None,
        store_cursor: cursor,
    });
}

/// First window of a history read, in milliseconds. A dense chat fills one
/// page inside it. A quiet chat widens the window until the page is full or
/// the read reaches the start of the thread.
const HISTORY_WINDOW_MS: u64 = 24 * 60 * 60 * 1000;
const HISTORY_READ_FAILED: &str =
    "Signal could not load older messages. The request can be tried again.";

fn older_page_outcome(
    loaded: Option<HistoryPage>,
) -> (
    Vec<Content>,
    bool,
    Option<&'static str>,
    Option<thinwire_protocol::HistoryStoreCursor>,
) {
    match loaded {
        Some(page) => (page.rows, page.more, None, page.cursor),
        None => (Vec::new(), true, Some(HISTORY_READ_FAILED), None),
    }
}

fn history_window(before: u64, span: u64) -> (u64, bool) {
    let start = before.saturating_sub(span);
    (start, start == 0)
}

/// Read one older page of a retained chat when no live worker is running.
/// The read is a task. `handle` does not wait on the store.
/// `false` when this thread has no tokio runtime, so the caller can answer.
pub(super) fn spawn_retained_older_page(
    conversation_id: String,
    before_message_id: String,
    store_cursor: Option<u64>,
    events: EventTx,
) -> bool {
    if tokio::runtime::Handle::try_current().is_err() {
        return false;
    }
    tokio::spawn(async move {
        let Ok(dir) = signal_session_path() else {
            let _ = events.send(AdapterEvent::OlderHistoryLoaded {
                protocol: ProtocolId::Signal,
                conversation_id,
                before_message_id,
                more: true,
                note: Some(HISTORY_READ_FAILED.to_string()),
                topic: None,
                store_cursor: None,
            });
            return;
        };
        load_retained_older_page(
            &dir,
            &events,
            &conversation_id,
            &before_message_id,
            store_cursor,
        )
        .await;
    });
    true
}

/// Exclusive end of the first history page. The store orders by timestamp and
/// has no limit, so the page must start at the current time. One millisecond
/// past `now_millis` keeps a message stamped at that millisecond inside
/// `start..before`.
fn initial_history_before(now_millis: u64) -> u64 {
    now_millis.saturating_add(1)
}

fn unix_now_millis() -> Option<u64> {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_millis();
    u64::try_from(millis).ok()
}

#[cfg(test)]
fn window_is_enough(count: usize, page: usize, reached_start: bool) -> bool {
    count >= page || reached_start
}

fn widen_history_span(before: u64, span: u64) -> u64 {
    let next = span.saturating_mul(2);
    if before.saturating_sub(next) == before.saturating_sub(span) {
        before
    } else {
        next
    }
}

/// One history read: the rows to show, whether an older page exists, and
/// the store cursor when this read skipped rows or must continue from
/// the store.
struct HistoryPage {
    rows: Vec<Content>,
    more: bool,
    cursor: Option<HistoryStoreCursor>,
}

impl HistoryPage {
    fn empty() -> Self {
        Self {
            rows: Vec::new(),
            more: false,
            cursor: None,
        }
    }
}

async fn fetch_history_page(
    store: &SqliteStore,
    url: &str,
    thread: &Thread,
    before: u64,
    before_id: Option<&str>,
) -> Result<HistoryPage, ()> {
    let pool = open_history_read(url).await?;
    let outcome = async {
        let mut span = HISTORY_WINDOW_MS;
        let mut page = NewestBound::new(HISTORY_PAGE);
        let mut good = 0usize;
        let mut skips = SkipRuns::new();
        let mut oldest_scanned: Option<u64> = None;
        let mut seen = HashSet::new();
        let mut cursor_before = before;
        let mut cursor_inclusive = HISTORY_SQL_INCLUDES_CURSOR;
        let mut hit_cap = false;
        let mut exhausted = false;
        loop {
            if seen.len() >= HISTORY_SCAN_CAP {
                hit_cap = true;
                break;
            }
            if good >= HISTORY_READ_LIMIT {
                break;
            }
            let (start, reached_start) = history_window(cursor_before, span);
            let ask = (HISTORY_SCAN_CAP - seen.len()).min(HISTORY_READ_LIMIT);
            let timestamps =
                read_history_timestamps(&pool, thread, start, cursor_before, cursor_inclusive, ask)
                    .await?;
            // Each timestamp is one row (`message` loads that row). The timestamp
            // query stops at `ask`, which is at most `HISTORY_READ_LIMIT`.
            if timestamps.is_empty() {
                match history_read_after(good, 0, seen.len(), reached_start) {
                    HistoryRead::Widen => {
                        span = widen_history_span(cursor_before, span);
                        continue;
                    }
                    HistoryRead::Stop | HistoryRead::Older => {
                        exhausted = true;
                        break;
                    }
                }
            }
            let fresh = observe_history_rows(&mut seen, &timestamps);
            let oldest = timestamps.last().copied();
            for ts in fresh {
                oldest_scanned = Some(oldest_scanned.map_or(ts, |old| old.min(ts)));
                let loaded = store.message(thread, ts).await.map_err(|_| ());
                let kept_id = match &loaded {
                    Ok(Some(value)) => Some(content_history_key(value).1),
                    Ok(None) | Err(()) => None,
                };
                let kept =
                    note_history_row(&mut page, loaded, before, before_id, content_history_key);
                if kept {
                    good += 1;
                    if let Some(id) = kept_id {
                        skips.kept(id);
                    }
                } else if kept_id.is_none() {
                    skips.skip();
                }
            }
            match history_read_after(good, timestamps.len(), seen.len(), reached_start) {
                HistoryRead::Older => {
                    cursor_before = oldest.unwrap_or(cursor_before);
                    cursor_inclusive = false;
                }
                HistoryRead::Widen => span = widen_history_span(cursor_before, span),
                HistoryRead::Stop => {
                    if seen.len() >= HISTORY_SCAN_CAP && good < HISTORY_READ_LIMIT {
                        hit_cap = true;
                    } else if timestamps.len() < ask {
                        exhausted = true;
                    }
                    break;
                }
            }
        }
        let shown = page.ids();
        let (rows, overflow) = page.finish(true);
        // A continuation timestamp is safe when every kept row is on the
        // page. A fuller read drops the oldest good rows, so the next page
        // must start at the oldest shown message id.
        let resume =
            hit_cap && good <= HISTORY_PAGE && oldest_scanned.is_some_and(|ts| ts < before);
        let more = history_page_more(hit_cap, exhausted, rows.is_empty(), resume)
            || (!rows.is_empty() && overflow);
        let cursor = cursor_for_page(oldest_scanned, resume, more, skips, &shown);
        Ok(HistoryPage { rows, more, cursor })
    }
    .await;
    pool.close().await;
    outcome
}

/// A missing row and a row that fails to decode are both skipped. The error
/// is logged with no message text, and the rest of the page stays.
///
/// What the next store read should do after one bounded timestamp batch.
enum HistoryRead {
    /// The batch filled `HISTORY_READ_LIMIT`, so older timestamps exist.
    Older,
    /// The time window is narrow. The store may hold rows further back.
    Widen,
    /// The page filled, the store ended, or the scan cap was reached.
    Stop,
}

/// A skipped row does not end the page. A full limit means the store has
/// older timestamps. A short batch widens the window until the start, and
/// only then is the store exhausted. The scan cap stops this page; the next
/// page can continue.
fn history_read_after(
    good: usize,
    batch_len: usize,
    scanned: usize,
    reached_start: bool,
) -> HistoryRead {
    if good >= HISTORY_READ_LIMIT || scanned >= HISTORY_SCAN_CAP {
        HistoryRead::Stop
    } else if batch_len >= HISTORY_READ_LIMIT {
        HistoryRead::Older
    } else if reached_start {
        HistoryRead::Stop
    } else {
        HistoryRead::Widen
    }
}

/// Timestamps this page has not scanned yet. A widened read returns rows the
/// page already counted; those are not scanned again.
fn observe_history_rows(seen: &mut HashSet<u64>, timestamps: &[u64]) -> Vec<u64> {
    let mut fresh = Vec::new();
    for ts in timestamps {
        if seen.insert(*ts) {
            fresh.push(*ts);
        }
    }
    fresh
}

/// An empty page asks again only when `resume` is set. That cursor is older
/// than this read, so the same request is not sent twice. A non-empty page
/// at the cap stays open. Otherwise `more` is false only when a read
/// returned fewer rows than asked.
fn history_page_more(hit_cap: bool, exhausted: bool, page_empty: bool, resume: bool) -> bool {
    if page_empty {
        resume
    } else {
        hit_cap || !exhausted
    }
}

/// `true` when the row was kept as a newly seen page candidate.
fn note_history_row<T>(
    page: &mut NewestBound<T>,
    row: Result<Option<T>, ()>,
    before: u64,
    before_id: Option<&str>,
    key_of: impl FnOnce(&T) -> (u64, String),
) -> bool {
    let value = match row {
        Ok(Some(value)) => value,
        Ok(None) => return false,
        Err(()) => {
            tracing::warn!("signal history skipped a row that did not decode");
            return false;
        }
    };
    let (millis, id) = key_of(&value);
    if !is_on_history_page(millis, &id, before, before_id) {
        return false;
    }
    let duplicate = page.rows.iter().any(|row| row.id == id);
    page.consider(millis, id, value);
    !duplicate
}

fn history_store_url() -> Option<String> {
    let path = signal_session_path().ok()?;
    sqlite_store_path(&path).to_str().map(str::to_string)
}

async fn open_history_read(url: &str) -> Result<sqlx::SqlitePool, ()> {
    let options = super::cipher::connect_options(url, false, true)?;
    sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .map_err(|_| ())
}

/// Newest timestamps in the window, at most `limit` rows.
/// presage `messages()` loads every row of the window. This query stops early.
async fn read_history_timestamps(
    pool: &sqlx::SqlitePool,
    thread: &Thread,
    start: u64,
    end: u64,
    include_end: bool,
    limit: usize,
) -> Result<Vec<u64>, ()> {
    let (group_key, recipient) = thread_store_keys(thread);
    let start = i64::try_from(start).map_err(|_| ())?;
    let end = i64::try_from(end).map_err(|_| ())?;
    let limit = i64::try_from(limit).map_err(|_| ())?;
    let sql = if include_end {
        HISTORY_TIMESTAMPS_INCLUSIVE
    } else {
        HISTORY_TIMESTAMPS_EXCLUSIVE
    };
    let rows = sqlx::query(sql)
        .bind(group_key)
        .bind(recipient)
        .bind(start)
        .bind(end)
        .bind(limit)
        .fetch_all(pool)
        .await
        .map_err(|_| ())?;
    rows.iter()
        .map(|row| {
            let ts: i64 = sqlx::Row::try_get(row, 0).map_err(|_| ())?;
            u64::try_from(ts).map_err(|_| ())
        })
        .collect()
}

const HISTORY_TIMESTAMPS_EXCLUSIVE: &str = "\
SELECT ts FROM thread_messages \
WHERE thread_id = ( \
    SELECT id FROM threads WHERE group_master_key = ? OR recipient_id = ?) \
    AND ts >= ? AND ts < ? \
ORDER BY ts DESC \
LIMIT ?";

const HISTORY_TIMESTAMPS_INCLUSIVE: &str = "\
SELECT ts FROM thread_messages \
WHERE thread_id = ( \
    SELECT id FROM threads WHERE group_master_key = ? OR recipient_id = ?) \
    AND ts >= ? AND ts <= ? \
ORDER BY ts DESC \
LIMIT ?";

fn thread_store_keys(thread: &Thread) -> (Option<&[u8]>, Option<Uuid>) {
    match thread {
        Thread::Group(key) => (Some(key.as_slice()), None),
        Thread::Contact(service_id) => (None, Some(service_id.raw_uuid())),
    }
}

/// Query bounds for one history window.
/// The SQL read is exclusive of the cursor. `include_before` remains for a
/// caller that still wants the cursor millisecond in the bound.
#[cfg(test)]
fn history_bounds(
    start: u64,
    before: u64,
    include_before: bool,
) -> (std::ops::Bound<u64>, std::ops::Bound<u64>) {
    let end = if include_before {
        std::ops::Bound::Included(before)
    } else {
        std::ops::Bound::Excluded(before)
    };
    (std::ops::Bound::Included(start), end)
}

/// `true` when this row is strictly older than the cursor.
/// The id is `{millis}:{sender}`, so peers of one millisecond stay ordered.
fn is_on_history_page(millis: u64, id: &str, before: u64, before_id: Option<&str>) -> bool {
    match before_id {
        Some(cursor) => millis < before || (millis == before && id < cursor),
        None => millis < before,
    }
}

/// The newest `limit` rows, ordered oldest first. The buffer never grows
/// past `limit`, however many rows the window contains.
struct NewestBound<T> {
    rows: Vec<OrderedRow<T>>,
    limit: usize,
    overflow: bool,
}

struct OrderedRow<T> {
    millis: u64,
    id: String,
    value: T,
}

impl<T> NewestBound<T> {
    fn new(limit: usize) -> Self {
        Self {
            rows: Vec::new(),
            limit,
            overflow: false,
        }
    }

    fn consider(&mut self, millis: u64, id: String, value: T) {
        if self.limit == 0 {
            self.overflow = true;
            return;
        }
        if self.rows.iter().any(|row| row.id == id) {
            return;
        }
        let newer_than_oldest = self
            .rows
            .first()
            .is_none_or(|oldest| (millis, id.as_str()) > (oldest.millis, oldest.id.as_str()));
        if self.rows.len() == self.limit && !newer_than_oldest {
            self.overflow = true;
            return;
        }
        if self.rows.len() == self.limit {
            self.rows.remove(0);
            self.overflow = true;
        }
        let index = self
            .rows
            .iter()
            .position(|row| (row.millis, row.id.as_str()) > (millis, id.as_str()))
            .unwrap_or(self.rows.len());
        self.rows.insert(index, OrderedRow { millis, id, value });
    }

    fn ids(&self) -> Vec<String> {
        self.rows.iter().map(|row| row.id.clone()).collect()
    }

    fn finish(self, reached_start: bool) -> (Vec<T>, bool) {
        let more = self.overflow || !reached_start;
        (self.rows.into_iter().map(|row| row.value).collect(), more)
    }
}

/// Unreadable rows in scan order, newest first. Each run names the shown
/// message it sits older than. `None` means the run is newer than every
/// kept row.
struct SkipRuns {
    runs: Vec<HistorySkipRun>,
    last_kept: Option<String>,
    open: Option<HistorySkipRun>,
}

impl SkipRuns {
    fn new() -> Self {
        Self {
            runs: Vec::new(),
            last_kept: None,
            open: None,
        }
    }

    fn skip(&mut self) {
        if let Some(run) = self.open.as_mut() {
            run.skipped = run.skipped.saturating_add(1);
        } else {
            self.open = Some(HistorySkipRun {
                after_id: self.last_kept.clone(),
                skipped: 1,
            });
        }
    }

    fn kept(&mut self, id: String) {
        self.close();
        self.last_kept = Some(id);
    }

    fn close(&mut self) {
        if let Some(run) = self.open.take()
            && run.skipped > 0
        {
            self.runs.push(run);
        }
    }

    /// `shown` is oldest first. A run older than every shown row is reported
    /// only when the next read will not scan it again.
    fn finish(mut self, shown: &[String], report_trailing: bool) -> (Vec<HistorySkipRun>, u32) {
        self.close();
        let oldest = shown.first().map(String::as_str);
        let shown_ids: HashSet<&str> = shown.iter().map(String::as_str).collect();
        let mut out: Vec<HistorySkipRun> = Vec::new();
        for run in self.runs {
            if run.skipped == 0 {
                continue;
            }
            let after_id = match run.after_id.as_deref() {
                Some(id) if shown_ids.contains(id) => Some(id),
                Some(_) => oldest,
                None => None,
            };
            let trailing = matches!(after_id, Some(id) if Some(id) == oldest);
            if trailing && !report_trailing {
                continue;
            }
            let after_id = after_id.map(str::to_string);
            if let Some(last) = out.last_mut()
                && last.after_id == after_id
            {
                last.skipped = last.skipped.saturating_add(run.skipped);
            } else {
                out.push(HistorySkipRun {
                    after_id,
                    skipped: run.skipped,
                });
            }
        }
        let skipped = out
            .iter()
            .fold(0u32, |sum, run| sum.saturating_add(run.skipped));
        (out, skipped)
    }
}

fn cursor_for_page(
    oldest_scanned: Option<u64>,
    resume: bool,
    more: bool,
    skips: SkipRuns,
    shown: &[String],
) -> Option<HistoryStoreCursor> {
    let (runs, skipped) = skips.finish(shown, resume || !more);
    // `resume` is true only when `oldest_scanned` is `Some`.
    // The core reads `before_ms` only when `resume` is true.
    // Zero is the value when this page scanned no row.
    (skipped > 0 || resume).then_some(HistoryStoreCursor {
        before_ms: oldest_scanned.unwrap_or(0),
        skipped,
        resume,
        runs,
    })
}

fn content_history_key(content: &Content) -> (u64, String) {
    let millis = content_millis(content);
    let id = signal_message_id(millis, &contact_id(&content.metadata.sender));
    (millis, id)
}

fn content_millis(content: &Content) -> u64 {
    u64::try_from(content.metadata.client_timestamp.timestamp_millis()).unwrap_or(0)
}

fn thread_of(conversation_id: &str, group_key: Option<[u8; 32]>) -> Option<Thread> {
    if super::group::is_group_id(conversation_id) {
        return group_key.map(Thread::Group);
    }
    service_id_of(conversation_id).map(Thread::Contact)
}

fn service_id_of(conversation_id: &str) -> Option<ServiceId> {
    if let Some(rest) = conversation_id.strip_prefix("pni:") {
        let uuid = Uuid::parse_str(rest).ok()?;
        return Some(ServiceId::Pni(uuid.into()));
    }
    let uuid = Uuid::parse_str(conversation_id).ok()?;
    Some(ServiceId::Aci(uuid.into()))
}

fn contact_id(service_id: &ServiceId) -> String {
    match service_id {
        ServiceId::Pni(_) => format!("pni:{}", service_id.raw_uuid()),
        ServiceId::Aci(_) => service_id.raw_uuid().to_string(),
    }
}

fn signal_message_id(sent_millis: u64, sender: &str) -> String {
    format!("{sent_millis}:{sender}")
}

fn visible_title(name: &str, id: &str) -> String {
    if name.trim().is_empty() {
        super::names::unknown_person(id)
    } else {
        name.to_string()
    }
}

fn live_unread(counts: &mut HashMap<String, u32>, id: &str, inbound: bool, viewed: bool) -> u32 {
    if !inbound || viewed {
        counts.insert(id.to_string(), 0);
        return 0;
    }
    let next = counts.get(id).copied().unwrap_or(0).saturating_add(1);
    counts.insert(id.to_string(), next);
    next
}

fn read_row(mut row: Conversation) -> Conversation {
    row.unread = 0;
    row
}

/// Store and emit a row rebuilt from the store.
/// The store row starts at unread zero. The count comes from the worker map.
fn emit_refreshed_row(
    events: &EventTx,
    rows: &mut HashMap<String, Conversation>,
    unread: &HashMap<String, u32>,
    mut conversation: Conversation,
) {
    conversation.unread = unread.get(&conversation.id).copied().unwrap_or(0);
    remember_row(rows, &conversation);
    emit_conversation(events, conversation);
}

/// Clear the unread count stored on a `Viewed` job.
/// `None` means the user left the open chat, so no badge changes.
fn clear_viewed(
    events: &EventTx,
    unread: &mut HashMap<String, u32>,
    rows: &mut HashMap<String, Conversation>,
    conversation_id: Option<String>,
) {
    let Some(id) = conversation_id else {
        return;
    };
    unread.insert(id.clone(), 0);
    if let Some(row) = rows.get(&id).cloned() {
        let row = read_row(row);
        rows.insert(id, row.clone());
        emit_conversation(events, row);
    }
}

/// The chat of a live message: the person, or the group.
fn live_chat_id(content: &Content) -> Option<String> {
    Some(thread_chat_id(&Thread::try_from(content).ok()?))
}

fn thread_chat_id(thread: &Thread) -> String {
    match thread {
        Thread::Contact(id) => contact_id(id),
        Thread::Group(key) => super::group::group_id(key),
    }
}

/// Keep the read book in step with the unread count of `chat` after a live
/// message. A message that added one to the count goes into the book. A
/// count of 0 (an own message, or the open chat) empties the chat.
fn note_unread(
    book: &mut super::read_sync::ReadBook,
    content: &Content,
    chat: &str,
    before: u32,
    after: u32,
) {
    if after == 0 {
        book.clear(chat);
        return;
    }
    if after > before && matches!(content.body, ContentBody::DataMessage(_)) {
        let sender = content.metadata.sender.raw_uuid().to_string();
        let millis =
            u64::try_from(content.metadata.client_timestamp.timestamp_millis()).unwrap_or(0);
        book.note(chat, &sender, millis);
    }
}

/// The sender of a read item: the ACI as text, or as 16 bytes.
fn read_sender(read: &presage::libsignal_service::proto::sync_message::Read) -> Option<String> {
    if let Some(text) = read.sender_aci.as_deref() {
        return Uuid::parse_str(text).ok().map(|uuid| uuid.to_string());
    }
    let bytes = read.sender_aci_binary.as_deref()?;
    Uuid::from_slice(bytes).ok().map(|uuid| uuid.to_string())
}

/// Another device of the account read messages (a read sync message). The
/// count of each chat goes down to its messages that stay unread, and the
/// row goes out again.
fn apply_read_sync(
    events: &EventTx,
    content: &Content,
    book: &mut super::read_sync::ReadBook,
    unread: &mut HashMap<String, u32>,
    rows: &mut HashMap<String, Conversation>,
) {
    let ContentBody::SynchronizeMessage(sync) = &content.body else {
        return;
    };
    for read in &sync.read {
        let (Some(sender), Some(millis)) = (read_sender(read), read.timestamp) else {
            continue;
        };
        let Some((chat, left)) = book.read(&sender, millis) else {
            continue;
        };
        let count = unread.get(&chat).copied().unwrap_or(0).min(left);
        unread.insert(chat.clone(), count);
        if let Some(row) = rows.get_mut(&chat)
            && row.unread != count
        {
            row.unread = count;
            emit_conversation(events, row.clone());
        }
    }
}

/// Another device of the account read messages: the timers of these messages
/// and of the older ones of their chats start. The start is the time of the
/// sync message, because the read can be from a time when the app was closed.
/// Call it before [`apply_read_sync`]: that takes the read messages out of
/// `unread`.
fn start_read_timers(
    book: &mut Expiry,
    content: &Content,
    unread: &super::read_sync::ReadBook,
    now: u64,
) {
    let ContentBody::SynchronizeMessage(sync) = &content.body else {
        return;
    };
    let at = match content_millis(content) {
        0 => now,
        at => at.min(now),
    };
    for read in &sync.read {
        let (Some(sender), Some(millis)) = (read_sender(read), read.timestamp) else {
            continue;
        };
        book.read_message(&signal_message_id(millis, &sender), at);
        // A message with no timer can stand after older ones that have one.
        if let Some(chat) = unread.chat_of(&sender, millis) {
            book.read_chat(chat, millis, at);
        }
    }
}

fn remember_row(rows: &mut HashMap<String, Conversation>, conversation: &Conversation) {
    rows.insert(conversation.id.clone(), conversation.clone());
}

/// The phone asks the linked devices to read the storage service again.
/// Presage then saves the groups that the storage service lists.
fn asks_storage_sync(content: &Content) -> bool {
    use presage::libsignal_service::proto::sync_message::Content as SyncContent;
    use presage::libsignal_service::proto::sync_message::fetch_latest::Type;
    match &content.body {
        ContentBody::SynchronizeMessage(sync) => matches!(
            sync.content.as_ref(),
            Some(SyncContent::FetchLatest(fetch)) if fetch.r#type() == Type::StorageManifest
        ),
        _ => false,
    }
}

/// The text and the attachments of a transcript of a message that this
/// account sent from another device.
/// The row id of the message that `content` replies to.
fn quote_of(content: &Content) -> Option<String> {
    use presage::libsignal_service::proto::sync_message::Content as SyncContent;
    let quote = match &content.body {
        ContentBody::DataMessage(data) => data.quote.as_ref(),
        ContentBody::SynchronizeMessage(sync) => match sync.content.as_ref() {
            Some(SyncContent::Sent(sent)) => sent.message.as_ref()?.quote.as_ref(),
            _ => None,
        },
        _ => None,
    }?;
    Some(signal_message_id(quote.id?, quote.author_aci.as_deref()?))
}

/// The address of the first link preview of a message, when it has one.
fn preview_url(content: &Content) -> Option<&str> {
    use presage::libsignal_service::proto::sync_message::Content as SyncContent;
    let previews = match &content.body {
        ContentBody::DataMessage(data) => data.preview.as_slice(),
        ContentBody::SynchronizeMessage(sync) => match sync.content.as_ref() {
            Some(SyncContent::Sent(sent)) => sent.message.as_ref()?.preview.as_slice(),
            _ => &[],
        },
        _ => &[],
    };
    previews
        .iter()
        .filter_map(|preview| preview.url.as_deref())
        .find(|url| !url.trim().is_empty())
}

/// The data message of `content`: of a message to this account, or of a
/// transcript of a message that this account sent from another device.
fn data_of(content: &Content) -> Option<&presage::libsignal_service::proto::DataMessage> {
    use presage::libsignal_service::proto::sync_message::Content as SyncContent;
    match &content.body {
        ContentBody::DataMessage(data) => Some(data),
        ContentBody::SynchronizeMessage(sync) => match sync.content.as_ref() {
            Some(SyncContent::Sent(sent)) => sent.message.as_ref(),
            _ => None,
        },
        _ => None,
    }
}

fn sent_sync_parts(
    sync: &presage::libsignal_service::proto::SyncMessage,
) -> (Option<&str>, &[presage::proto::AttachmentPointer]) {
    use presage::libsignal_service::proto::sync_message::Content as SyncContent;
    match sync.content.as_ref() {
        Some(SyncContent::Sent(sent)) => match sent.message.as_ref() {
            Some(message) => (message.body.as_deref(), message.attachments.as_slice()),
            None => (None, &[]),
        },
        _ => (None, &[]),
    }
}

async fn remember_group_title(
    manager: &Manager<SqliteStore, Registered>,
    content: &Content,
    titles: &mut HashMap<String, String>,
) {
    let Ok(Thread::Group(key)) = Thread::try_from(content) else {
        return;
    };
    let id = super::group::group_id(&key);
    if titles.contains_key(&id) {
        return;
    }
    let stored = manager
        .store()
        .group(key)
        .await
        .ok()
        .flatten()
        .map(|group| group.title);
    let title = super::group::group_chat(&key, stored.as_deref().unwrap_or("")).title;
    titles.insert(id, title);
}

fn conversation_from_contact(contact: &Contact, names: &HashMap<String, String>) -> Conversation {
    let id = contact.uuid.to_string();
    let title = names
        .get(&id)
        .filter(|name| !name.trim().is_empty())
        .cloned()
        .unwrap_or_else(|| visible_title(&contact.name, &id));
    Conversation {
        protocol: ProtocolId::Signal,
        id: id.clone(),
        title,
        participant: id,
        preview: String::new(),
        unread: 0,
        order: i64::from(contact.inbox_position),
        last_at: 0,
        is_group: false,
        writable: true,
        muted: false,
        placeholder: false,
        has_topics: false,
        avatar: Default::default(),
        mentions_notify: false,
    }
}

fn conversation_from_group(key: &[u8], group: &Group) -> Conversation {
    let chat = super::group::group_chat(key, &group.title);
    Conversation {
        protocol: ProtocolId::Signal,
        id: chat.id.clone(),
        title: chat.title,
        participant: chat.id,
        preview: String::new(),
        unread: 0,
        order: 0,
        last_at: 0,
        is_group: chat.is_group,
        writable: true,
        muted: false,
        placeholder: false,
        has_topics: false,
        avatar: Default::default(),
        mentions_notify: false,
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "a live envelope updates the row, the unread count, and the known set"
)]
fn emit_incoming(
    events: &EventTx,
    content: &Content,
    names: &HashMap<String, String>,
    group_titles: &HashMap<String, String>,
    known: &mut HashSet<String>,
    unread: &mut HashMap<String, u32>,
    viewed: Option<&str>,
    rows: &mut HashMap<String, Conversation>,
    media: Option<&super::media::MediaBook>,
) -> bool {
    // The receive stream: a message that the server pushes now (#32).
    let Some((mut conversation, message)) = row_and_message(
        content,
        names,
        group_titles,
        thinwire_protocol::Arrival::Live,
        media,
    ) else {
        return false;
    };
    let open = viewed == Some(conversation.id.as_str());
    conversation.unread = live_unread(unread, &conversation.id, !message.outbound, open);
    known.insert(conversation.id.clone());
    remember_row(rows, &conversation);
    emit_conversation(events, conversation);
    emit_with_sender(events, content, names, message);
    true
}

/// One message, after the person who sent it (ADR 0010, rule 11). A person
/// goes out with each message, so a new name reaches the older rows too.
fn emit_with_sender(
    events: &EventTx,
    content: &Content,
    names: &HashMap<String, String>,
    message: ChatMessage,
) {
    if message.sender_id.is_some() {
        emit_user(events, ProtocolId::Signal, sender_of(content, names));
    }
    emit_message(events, message);
}

/// The person who sent `content`. The id is the id of the one-to-one chat
/// with that person, so the picture of that chat is the picture of the person.
fn sender_of(content: &Content, names: &HashMap<String, String>) -> User {
    let id = contact_id(&content.metadata.sender);
    let name = names
        .get(&id)
        .filter(|name| !name.is_empty())
        .cloned()
        .unwrap_or_else(|| {
            let uuid = content.metadata.sender.raw_uuid().to_string();
            super::group::sender_name(&uuid, names)
        });
    User::named(UserId::new(id), name)
}

fn emit_content(
    events: &EventTx,
    content: &Content,
    names: &HashMap<String, String>,
    group_titles: &HashMap<String, String>,
    rows: &mut HashMap<String, Conversation>,
    unread: Option<&HashMap<String, u32>>,
    media: Option<&super::media::MediaBook>,
) {
    // Stored messages (chat list, older pages): never notify.
    let Some((conversation, message)) = row_and_message(
        content,
        names,
        group_titles,
        thinwire_protocol::Arrival::History,
        media,
    ) else {
        return;
    };
    if let Some(unread) = unread {
        emit_refreshed_row(events, rows, unread, conversation);
    } else {
        remember_row(rows, &conversation);
        emit_conversation(events, conversation);
    }
    emit_with_sender(events, content, names, message);
}

fn row_and_message(
    content: &Content,
    names: &HashMap<String, String>,
    group_titles: &HashMap<String, String>,
    arrival: thinwire_protocol::Arrival,
    media: Option<&super::media::MediaBook>,
) -> Option<(Conversation, ChatMessage)> {
    let (text, attachments, sent) = match &content.body {
        ContentBody::DataMessage(data) => {
            (data.body.as_deref(), data.attachments.as_slice(), false)
        }
        ContentBody::SynchronizeMessage(sync) => {
            let (text, attachments) = sent_sync_parts(sync);
            (text, attachments, true)
        }
        _ => (None, &[][..], false),
    };
    // A message with no text shows the label of its first attachment, or of
    // its sticker. A message with only a link preview shows the address of
    // the preview.
    let caption = text.filter(|text| !text.trim().is_empty());
    let data = data_of(content);
    let sticker = data
        .and_then(|data| data.sticker.as_ref())
        .and_then(|sticker| sticker.data.as_ref());
    // View-once media shows one time on the phone. It does not download
    // here, and the row keeps the label.
    let view_once = data.is_some_and(|data| data.is_view_once == Some(true));
    let has_sticker = data.is_some_and(|data| data.sticker.is_some());
    let label = attachments
        .first()
        .map(|pointer| super::media::label(super::media::kind(pointer)))
        .or_else(|| has_sticker.then_some(super::media::STICKER_LABEL));
    let body = caption.or(label).or_else(|| preview_url(content));
    let incoming = match &content.body {
        ContentBody::DataMessage(_) => super::message::Incoming::Data(body),
        ContentBody::SynchronizeMessage(_) if sent => super::message::Incoming::SentSync(body),
        _ => super::message::Incoming::Other,
    };
    let shown = super::message::visible_text(incoming)?;
    let thread = Thread::try_from(content).ok()?;
    let uuid = content.metadata.sender.raw_uuid().to_string();
    let (conversation_id, title, is_group) = match &thread {
        Thread::Contact(id) => {
            let conversation_id = contact_id(id);
            let title = names
                .get(&conversation_id)
                .filter(|name| !name.is_empty())
                .cloned()
                .or_else(|| names.get(&uuid).filter(|name| !name.is_empty()).cloned())
                .unwrap_or_else(|| visible_title("", &conversation_id));
            (conversation_id, title, false)
        }
        Thread::Group(key) => {
            let conversation_id = super::group::group_id(key);
            let title = group_titles
                .get(&conversation_id)
                .cloned()
                .unwrap_or_else(|| super::group::group_chat(key, "").title);
            (conversation_id, title, true)
        }
    };
    let sent_millis =
        u64::try_from(content.metadata.client_timestamp.timestamp_millis()).unwrap_or(0);
    let mut message = ChatMessage {
        protocol: ProtocolId::Signal,
        conversation_id: conversation_id.clone(),
        id: signal_message_id(sent_millis, &contact_id(&content.metadata.sender)),
        body: shown.body.to_string(),
        outbound: shown.outbound,
        delivery: Delivery::Sent,
        sent_at: super::time::sent_at_secs(sent_millis),
        arrival,
        topic: None,
        links: Vec::new(),
        photo: None,
        audio: None,
        video: None,
        file: None,
        reactions: Vec::new(),
        reply_quote: None,
        reply_to: quote_of(content),
        edited: false,
        keyboard: None,
        link_preview: None,
        sender_id: (!shown.outbound).then(|| UserId::new(contact_id(&content.metadata.sender))),
        mentions_me: false,
    };
    if let Some(media) = media
        && !view_once
    {
        media.dress(&mut message, attachments, caption, sticker);
    }
    let conversation = Conversation {
        protocol: ProtocolId::Signal,
        id: conversation_id.clone(),
        title,
        participant: conversation_id,
        preview: message.body.clone(),
        unread: 0,
        order: message.sent_at,
        last_at: message.sent_at,
        is_group,
        writable: true,
        muted: false,
        placeholder: false,
        has_topics: false,
        avatar: Default::default(),
        mentions_notify: false,
    };
    Some((conversation, message))
}

#[allow(
    clippy::too_many_arguments,
    reason = "a sent message refreshes the inbox row from the same maps as a live envelope"
)]
async fn send_text(
    manager: &mut Manager<SqliteStore, Registered>,
    session: &Session,
    outbound: &Outbound,
    events: &EventTx,
    names: &HashMap<String, String>,
    group_titles: &HashMap<String, String>,
    rows: &mut HashMap<String, Conversation>,
    unread: &mut HashMap<String, u32>,
) -> Result<u64, ()> {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| ())?
        .as_millis() as u64;
    let (attachments, photo) = upload_files(manager, &outbound.files).await?;
    let caption = outbound.body.trim();
    let own_aci = manager.registration_data().service_ids.aci.to_string();
    // A reply quotes the time and the author of its message. Signal clients
    // find the quoted text in their own copy.
    let quote = outbound
        .reply_to
        .as_deref()
        .and_then(super::react::target_of)
        .map(
            |(millis, author)| presage::libsignal_service::proto::data_message::Quote {
                id: Some(millis),
                author_aci: Some(author.unwrap_or(&own_aci).to_string()),
                ..Default::default()
            },
        );
    let data_message = DataMessage {
        body: (!caption.is_empty() || attachments.is_empty()).then(|| outbound.body.clone()),
        timestamp: Some(timestamp),
        attachments: attachments.clone(),
        quote,
        ..Default::default()
    };
    if super::group::is_group_id(&outbound.conversation_id) {
        let master_key = session
            .group_key(&outbound.conversation_id)
            .await
            .ok_or(())?;
        let data_message = in_group(manager, &master_key, data_message).await;
        manager
            .send_message_to_group(&master_key, data_message, timestamp)
            .await
            .map(|_| ())
            .map_err(|_| ())?;
    } else {
        let service_id = service_id_of(&outbound.conversation_id).ok_or(())?;
        manager
            .send_message(service_id, data_message, timestamp)
            .await
            .map(|_| ())
            .map_err(|_| ())?;
    }
    thinwire_protocol::emit_send_accepted(
        events,
        ProtocolId::Signal,
        &outbound.conversation_id,
        outbound.request,
    );
    let message = sent_message(outbound, timestamp, &attachments, photo, session.media());
    let id = message.id.clone();
    let conversation = sent_conversation(outbound, message.sent_at, names, group_titles);
    unread.insert(conversation.id.clone(), 0);
    remember_row(rows, &conversation);
    emit_conversation(events, conversation);
    emit_message(events, message);
    // A media row keeps no files, so it cannot be sent again.
    if outbound.files.is_empty() {
        session.remember(&id, &outbound.body).await;
    }
    Ok(timestamp)
}

/// The row of a message that this app sent. It shows its first photo from
/// the file of the user, with no download. A video gets its handle, as a
/// video of another device does.
fn sent_message(
    outbound: &Outbound,
    timestamp: u64,
    attachments: &[presage::proto::AttachmentPointer],
    photo: Option<thinwire_protocol::MessagePhoto>,
    media: &super::media::MediaBook,
) -> ChatMessage {
    let shown = shown_body(outbound);
    // The row shows one file. With more than one and no caption, the count
    // stays under the photo.
    let caption =
        (!outbound.body.trim().is_empty() || attachments.len() > 1).then(|| shown.clone());
    let mut message = ChatMessage {
        protocol: ProtocolId::Signal,
        conversation_id: outbound.conversation_id.clone(),
        id: signal_message_id(timestamp, "me"),
        body: shown,
        outbound: true,
        delivery: Delivery::Sent,
        sent_at: super::time::sent_at_secs(timestamp),
        arrival: thinwire_protocol::Arrival::History,
        topic: None,
        links: Vec::new(),
        photo: None,
        audio: None,
        video: None,
        file: None,
        reactions: Vec::new(),
        reply_quote: None,
        reply_to: outbound.reply_to.clone(),
        edited: false,
        keyboard: None,
        link_preview: None,
        sender_id: None,
        mentions_me: false,
    };
    media.dress_sent(&mut message, attachments, caption.as_deref(), photo);
    message
}

/// `data_message` as a message of the group of `master_key`, with the
/// revision of the group that the store has.
async fn in_group(
    manager: &Manager<SqliteStore, Registered>,
    master_key: &[u8; 32],
    data_message: DataMessage,
) -> DataMessage {
    let revision = manager
        .store()
        .group(*master_key)
        .await
        .ok()
        .flatten()
        .map_or(0, |group| group.revision);
    with_group_context(data_message, master_key, revision)
}

/// `data_message` with the context of its group. Presage sends a group
/// message to each member and does not add the context. A message with no
/// context is a one-to-one message for each member, and the other devices
/// of this account show it in a chat with no person.
fn with_group_context(
    mut data_message: DataMessage,
    master_key: &[u8; 32],
    revision: u32,
) -> DataMessage {
    data_message.group_v2 = Some(presage::libsignal_service::content::GroupContextV2 {
        master_key: Some(master_key.to_vec()),
        revision: Some(revision),
        ..Default::default()
    });
    data_message
}

/// Send one data message to a contact or a group, with the time of now.
async fn send_data(
    manager: &mut Manager<SqliteStore, Registered>,
    session: &Session,
    conversation_id: &str,
    mut data_message: DataMessage,
) -> Result<(), ()> {
    if signal_retained_slot(conversation_id).is_some() {
        return Err(());
    }
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| ())?
        .as_millis() as u64;
    data_message.timestamp = Some(timestamp);
    if super::group::is_group_id(conversation_id) {
        let master_key = session.group_key(conversation_id).await.ok_or(())?;
        let data_message = in_group(manager, &master_key, data_message).await;
        manager
            .send_message_to_group(&master_key, data_message, timestamp)
            .await
            .map(|_| ())
            .map_err(|_| ())
    } else {
        let service_id = service_id_of(conversation_id).ok_or(())?;
        manager
            .send_message(service_id, data_message, timestamp)
            .await
            .map(|_| ())
            .map_err(|_| ())
    }
}

/// One reaction of `content`: the chat, the row ids of the message, who
/// reacted, the emoji, and whether it is a removal.
struct ReactionParts {
    conversation_id: String,
    message_ids: Vec<String>,
    reactor: String,
    emoji: String,
    remove: bool,
}

/// A live reaction: a data message of another person, or a transcript of a
/// reaction that this account sent from another device. It sends the new
/// counts of the message.
fn emit_reaction(
    events: &EventTx,
    session: &Session,
    content: &Content,
    names: &HashMap<String, String>,
) {
    session.with_reactions(|own_aci, book| {
        let Some(parts) = reaction_parts(content, own_aci) else {
            return;
        };
        for message_id in parts.message_ids {
            let reactions = book.apply(
                &message_id,
                &parts.reactor,
                &parts.emoji,
                parts.remove,
                names,
            );
            let _ = events.send(AdapterEvent::MessageReactions {
                protocol: ProtocolId::Signal,
                conversation_id: parts.conversation_id.clone(),
                message_id,
                reactions,
            });
        }
    });
}

/// The reactions in one stored page apply in time order. Then each row of
/// the page that has reactions gets its counts. The rows are on screen
/// already, so the counts land on them.
fn emit_page_reactions(
    events: &EventTx,
    session: &Session,
    page: &[Content],
    names: &HashMap<String, String>,
) {
    session.with_reactions(|own_aci, book| {
        let mut reactions: Vec<(i64, ReactionParts)> = page
            .iter()
            .filter_map(|content| {
                let at = content.metadata.client_timestamp.timestamp_millis();
                reaction_parts(content, own_aci).map(|parts| (at, parts))
            })
            .collect();
        reactions.sort_by_key(|(at, _)| *at);
        for (_, parts) in reactions {
            for message_id in &parts.message_ids {
                book.apply(
                    message_id,
                    &parts.reactor,
                    &parts.emoji,
                    parts.remove,
                    names,
                );
            }
        }
        for content in page {
            let Ok(thread) = Thread::try_from(content) else {
                continue;
            };
            let millis =
                u64::try_from(content.metadata.client_timestamp.timestamp_millis()).unwrap_or(0);
            let message_id = signal_message_id(millis, &contact_id(&content.metadata.sender));
            let Some(reactions) = book.get(&message_id, names) else {
                continue;
            };
            let _ = events.send(AdapterEvent::MessageReactions {
                protocol: ProtocolId::Signal,
                conversation_id: match &thread {
                    Thread::Contact(id) => contact_id(id),
                    Thread::Group(key) => super::group::group_id(key),
                },
                message_id,
                reactions,
            });
        }
    });
}

fn reaction_parts(content: &Content, own_aci: &str) -> Option<ReactionParts> {
    use presage::libsignal_service::proto::sync_message::Content as SyncContent;
    let (reaction, mine) = match &content.body {
        ContentBody::DataMessage(data) => (data.reaction.as_ref(), false),
        ContentBody::SynchronizeMessage(sync) => match sync.content.as_ref() {
            Some(SyncContent::Sent(sent)) => (
                sent.message
                    .as_ref()
                    .and_then(|message| message.reaction.as_ref()),
                true,
            ),
            _ => (None, false),
        },
        _ => (None, false),
    };
    let reaction = reaction?;
    let author = reaction.target_author_aci.as_deref()?;
    let millis = reaction.target_sent_timestamp?;
    let thread = Thread::try_from(content).ok()?;
    let conversation_id = match &thread {
        Thread::Contact(id) => contact_id(id),
        Thread::Group(key) => super::group::group_id(key),
    };
    let sender = contact_id(&content.metadata.sender);
    let reactor = if mine || sender == own_aci {
        super::react::ME.to_string()
    } else {
        sender
    };
    Some(ReactionParts {
        conversation_id,
        message_ids: super::react::row_ids(millis, author, own_aci),
        reactor,
        emoji: reaction.emoji.clone().unwrap_or_default(),
        remove: reaction.remove.unwrap_or(false),
    })
}

fn command_failed(events: &EventTx, conversation_id: &str, detail: &str) {
    let _ = events.send(AdapterEvent::CommandFailed {
        protocol: ProtocolId::Signal,
        conversation_id: Some(conversation_id.to_string()),
        detail: detail.to_string(),
    });
}

/// The row of a sent message: the text, or what the files are.
fn shown_body(outbound: &Outbound) -> String {
    let caption = outbound.body.trim();
    if !caption.is_empty() || outbound.files.is_empty() {
        return outbound.body.clone();
    }
    match outbound.files.as_slice() {
        [one] if thinwire_protocol::is_gif_mime(one.mime()) => "[GIF]".into(),
        [one] if one.kind == thinwire_protocol::MediaKind::Photo => "[photo]".into(),
        [_] => "[video]".into(),
        many => format!("[{} files]", many.len()),
    }
}

/// Read and upload the files of a send. Any failure fails the send: no
/// message goes out with a part of its files. The photo is the first photo
/// of the files, for the row. It is `None` when the app cannot draw it.
async fn upload_files(
    manager: &Manager<SqliteStore, Registered>,
    files: &[thinwire_protocol::OutgoingFile],
) -> Result<
    (
        Vec<presage::proto::AttachmentPointer>,
        Option<thinwire_protocol::MessagePhoto>,
    ),
    (),
> {
    use presage::libsignal_service::sender::AttachmentSpec;
    if files.is_empty() {
        return Ok((Vec::new(), None));
    }
    if files.len() > SIGNAL_ATTACHMENTS {
        return Err(());
    }
    let shown = files
        .iter()
        .position(|file| super::media::is_photo_mime(file.mime()));
    let mut photo = None;
    let mut specs = Vec::with_capacity(files.len());
    for (index, file) in files.iter().enumerate() {
        // An error can hold the path. It stays out of the log.
        let size = tokio::fs::metadata(&file.path).await.map_err(|_| ())?.len();
        if size > thinwire_protocol::MAX_ATTACHMENT_BYTES {
            return Err(());
        }
        let mut data = tokio::fs::read(&file.path).await.map_err(|_| ())?;
        if shown == Some(index) {
            (data, photo) = tokio::task::spawn_blocking(move || {
                let photo = super::media::photo_from_bytes(&data);
                (data, photo)
            })
            .await
            .map_err(|_| ())?;
        }
        specs.push((
            AttachmentSpec {
                content_type: file.mime().to_string(),
                length: data.len(),
                file_name: Some(file.file_name()),
                preview: None,
                voice_note: None,
                borderless: None,
                width: None,
                height: None,
                caption: None,
                blur_hash: None,
            },
            data,
        ));
    }
    let uploaded = manager.upload_attachments(specs).await.map_err(|_| ())?;
    uploaded
        .into_iter()
        .collect::<Result<Vec<_>, _>>()
        .map(|pointers| (pointers, photo))
        .map_err(|_| ())
}

fn sent_conversation(
    outbound: &Outbound,
    sent_at: i64,
    names: &HashMap<String, String>,
    group_titles: &HashMap<String, String>,
) -> Conversation {
    let id = outbound.conversation_id.clone();
    let is_group = super::group::is_group_id(&id);
    let title = if is_group {
        group_titles
            .get(&id)
            .cloned()
            .unwrap_or_else(|| visible_title("", &id))
    } else {
        names
            .get(&id)
            .filter(|name| !name.is_empty())
            .cloned()
            .unwrap_or_else(|| visible_title("", &id))
    };
    Conversation {
        protocol: ProtocolId::Signal,
        id: id.clone(),
        title,
        participant: id,
        preview: shown_body(outbound),
        unread: 0,
        order: sent_at,
        last_at: sent_at,
        is_group,
        writable: true,
        muted: false,
        placeholder: false,
        has_topics: false,
        avatar: Default::default(),
        mentions_notify: false,
    }
}

/// How long the worker waits before the confirm open.
///
/// This is the first reconnect backoff. A gateway or auth glitch of a few
/// hundred milliseconds must not look like two removals.
const fn confirm_wait() -> std::time::Duration {
    super::reconnect::RECONNECT_BACKOFF
}

/// `true` when this generation is still current after the confirm wait.
///
/// The confirm open runs only after this returns `true`. A cancel or a new
/// generation during the wait returns `false`, and the worker does not open.
async fn wait_before_confirm(session: &Session, token: u64) -> bool {
    wait_backoff(session, token, confirm_wait()).await
}

/// `true` when this generation is still current after the wait.
async fn wait_backoff(session: &Session, token: u64, delay: std::time::Duration) -> bool {
    let deadline = tokio::time::Instant::now() + delay;
    while session.is_current(token) {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return true;
        }
        let slice = (deadline - now).min(super::reconnect::RECONNECT_POLL);
        tokio::time::sleep(slice).await;
    }
    false
}

const AVATAR_CHATS: usize = 50;

struct GroupAvatarFetch {
    key: [u8; 32],
    revision: u32,
}

#[derive(Default)]
struct AvatarPlan {
    ready: Vec<(String, Vec<u8>)>,
    profiles: Vec<(Uuid, [u8; 32])>,
    groups: Vec<GroupAvatarFetch>,
}

impl AvatarPlan {
    /// Contact sync stores the picture on the contact and stores no profile
    /// key (`ContactDetails.profileKey` is reserved), but presage can have
    /// the key from a message.
    async fn add_person(&mut self, store: &SqliteStore, contact: &Contact) {
        let picture = contact.avatar.as_ref().map(|avatar| &avatar.reader);
        if let Some(bytes) = picture.filter(|bytes| !bytes.is_empty()) {
            self.ready.push((contact.uuid.to_string(), bytes.to_vec()));
        } else if let Some(key) = contact_profile_key(store, contact).await {
            self.profiles.push((contact.uuid, key.bytes));
        }
    }

    /// `false`: the group has no picture. Presage keeps a downloaded
    /// picture, so the next run reads it.
    async fn add_group(
        &mut self,
        store: &SqliteStore,
        key: [u8; 32],
        avatar: &str,
        revision: u32,
    ) -> bool {
        if let Ok(Some(bytes)) = store.group_avatar(key, avatar).await
            && !bytes.is_empty()
        {
            self.ready.push((super::group::group_id(&key), bytes));
            return true;
        }
        if avatar.is_empty() {
            return false;
        }
        self.groups.push(GroupAvatarFetch { key, revision });
        true
    }

    /// Leave out the chats that this link looked for already.
    fn claim(&mut self, session: &Session) {
        let mut asks = session.pictures();
        self.ready.retain(|(id, _)| asks.claim(id));
        self.profiles
            .retain(|(uuid, _)| asks.claim(&uuid.to_string()));
        self.groups
            .retain(|group| asks.claim(&super::group::group_id(&group.key)));
    }
}

/// The pictures of the first chats.
async fn avatar_plan(store: &SqliteStore) -> AvatarPlan {
    let mut plan = AvatarPlan::default();
    if let Ok(contacts) = store.contacts().await {
        let mut people: Vec<Contact> = contacts.flatten().collect();
        people.sort_by_key(|contact| contact.inbox_position);
        for contact in people.into_iter().take(AVATAR_CHATS) {
            plan.add_person(store, &contact).await;
        }
    }
    if let Ok(stored) = store.groups().await {
        let mut pictured = 0;
        for item in stored.flatten() {
            if pictured >= AVATAR_CHATS {
                break;
            }
            let (key, group) = item;
            if plan
                .add_group(store, key, &group.avatar, group.revision)
                .await
            {
                pictured += 1;
            }
        }
    }
    plan
}

/// The pictures of the chats that the app shows.
async fn shown_avatar_plan(
    store: &SqliteStore,
    session: &Session,
    shown: Vec<String>,
) -> AvatarPlan {
    let mut plan = AvatarPlan::default();
    for id in shown {
        if super::group::is_group_id(&id) {
            let key = session.groups.lock().await.key(&id);
            if let Some(key) = key
                && let Ok(Some(group)) = store.group(key).await
            {
                plan.add_group(store, key, &group.avatar, group.revision)
                    .await;
            }
        } else if let Ok(uuid) = Uuid::parse_str(&id)
            && let Ok(Some(contact)) = store.contact_by_id(&ServiceId::Aci(uuid.into())).await
        {
            plan.add_person(store, &contact).await;
        }
    }
    plan
}

/// The contacts of the first [`AVATAR_CHATS`] chats that have no contact
/// name and no stored profile name, but have a profile key. The helper asks
/// Signal for their profile one time for each link.
async fn profile_name_plan(store: &SqliteStore) -> Vec<(Uuid, [u8; 32])> {
    let mut plan = Vec::new();
    let Ok(contacts) = store.contacts().await else {
        return plan;
    };
    let mut people: Vec<Contact> = contacts.flatten().collect();
    people.sort_by_key(|contact| contact.inbox_position);
    for contact in people.into_iter().take(AVATAR_CHATS) {
        if !contact.name.trim().is_empty() {
            continue;
        }
        let Some(key) = contact_profile_key(store, &contact).await else {
            continue;
        };
        if store
            .profile(contact.uuid, key)
            .await
            .ok()
            .flatten()
            .is_some()
        {
            continue;
        }
        plan.push((contact.uuid, key.bytes));
    }
    plan
}

fn start_avatar_fetches(
    manager: &Manager<SqliteStore, Registered>,
    session: &Arc<Session>,
    token: u64,
    events: &EventTx,
) {
    use presage::libsignal_service::zkgroup::profiles::ProfileKey;
    let manager = manager.clone();
    let session = Arc::clone(session);
    let events = events.clone();
    // `retrieve_group_avatar` is not `Send` (presage uses a thread-local rng).
    // The Signal worker runs on a `LocalSet`, so this task stays on it.
    tokio::task::spawn_local(async move {
        // Names first: a chat with no name is harder to find than one with
        // no picture. Presage keeps each fetched profile in the store, and
        // the refresh reads it from there.
        let mut named = false;
        for (uuid, key) in profile_name_plan(manager.store()).await {
            if !session.is_current(token) {
                return;
            }
            let _permit = Arc::clone(&session.downloads).acquire_owned().await.ok();
            let mut lookup = manager.clone();
            if let Ok(profile) = lookup
                .retrieve_profile_by_uuid(uuid, ProfileKey::create(key))
                .await
            {
                named |= profile_name_of(&profile).is_some();
            }
        }
        if named && session.is_current(token) {
            session.request_refresh();
        }
        let mut plan = avatar_plan(manager.store()).await;
        plan.claim(&session);
        fetch_avatars(&manager, &session, token, &events, plan).await;
    });
}

/// Get the pictures of the shown chats that this link did not look for yet.
fn start_shown_avatars(
    manager: &Manager<SqliteStore, Registered>,
    session: &Arc<Session>,
    token: u64,
    events: &EventTx,
) {
    let shown = session.pictures().take_waiting();
    if shown.is_empty() {
        return;
    }
    let manager = manager.clone();
    let session = Arc::clone(session);
    let events = events.clone();
    tokio::task::spawn_local(async move {
        let plan = shown_avatar_plan(manager.store(), &session, shown).await;
        fetch_avatars(&manager, &session, token, &events, plan).await;
    });
}

async fn fetch_avatars(
    manager: &Manager<SqliteStore, Registered>,
    session: &Arc<Session>,
    token: u64,
    events: &EventTx,
    plan: AvatarPlan,
) {
    use presage::libsignal_service::content::GroupContextV2;
    use presage::libsignal_service::zkgroup::profiles::ProfileKey;
    for (id, bytes) in plan.ready {
        if !session.is_current(token) {
            return;
        }
        send_chat_avatar(events, session, token, id, bytes).await;
    }
    for (uuid, key) in plan.profiles {
        if !session.is_current(token) {
            return;
        }
        let _permit = Arc::clone(&session.downloads).acquire_owned().await.ok();
        let mut lookup = manager.clone();
        let Ok(Some(bytes)) = lookup
            .retrieve_profile_avatar_by_uuid(uuid, ProfileKey::create(key))
            .await
        else {
            continue;
        };
        send_chat_avatar(events, session, token, uuid.to_string(), bytes).await;
    }
    for fetch in plan.groups {
        if !session.is_current(token) {
            return;
        }
        let _permit = Arc::clone(&session.downloads).acquire_owned().await.ok();
        let mut lookup = manager.clone();
        let context = GroupContextV2 {
            master_key: Some(fetch.key.to_vec()),
            revision: Some(fetch.revision),
            ..Default::default()
        };
        let Ok(Some(bytes)) = lookup.retrieve_group_avatar(context).await else {
            continue;
        };
        let id = super::group::group_id(&fetch.key);
        send_chat_avatar(events, session, token, id, bytes).await;
    }
}

async fn send_chat_avatar(
    events: &EventTx,
    session: &Session,
    token: u64,
    conversation_id: String,
    bytes: Vec<u8>,
) {
    let small = tokio::task::spawn_blocking(move || {
        thinwire_protocol::photo_resize::avatar_from_bytes(&bytes)
    })
    .await
    .ok()
    .flatten();
    let Some(small) = small else {
        return;
    };
    if !session.is_current(token) {
        return;
    }
    let _ = events.send(AdapterEvent::ChatAvatar {
        protocol: ProtocolId::Signal,
        conversation_id,
        bytes: thinwire_protocol::ImageBytes::new(small),
    });
}

/// Start the photo downloads that wait for `conversation_id`. Each photo
/// comes back as its row with the image. A result of an ended attempt is
/// dropped.
fn start_photo_downloads(
    manager: &Manager<SqliteStore, Registered>,
    session: &Arc<Session>,
    token: u64,
    events: &EventTx,
    conversation_id: &str,
) {
    for job in session.media().take_jobs(conversation_id) {
        let manager = manager.clone();
        let session = Arc::clone(session);
        let events = events.clone();
        tokio::spawn(async move {
            let _permit = Arc::clone(&session.downloads).acquire_owned().await.ok();
            let bytes = manager.get_attachment(&job.pointer).await.ok();
            let photo = match bytes {
                Some(bytes) => {
                    let decode = job.clone();
                    tokio::task::spawn_blocking(move || decode.photo(&bytes))
                        .await
                        .ok()
                        .flatten()
                }
                None => None,
            };
            if photo.is_none() {
                tracing::debug!("a signal photo did not download");
            }
            if !session.is_current(token) {
                return;
            }
            if let Some(message) = session.media().finish(job, photo) {
                emit_message(&events, message);
            }
        });
    }
}

/// Download the audio `file_id` into the voice folder. The answer is
/// `VoiceReady`, or `VoiceFailed` when no row has the handle, or when the
/// download or the write failed.
fn download_voice(
    manager: &Manager<SqliteStore, Registered>,
    session: &Arc<Session>,
    token: u64,
    events: &EventTx,
    file_id: i32,
) {
    let clip = Clip::audio(ProtocolId::Signal, file_id);
    let folder = super::path::voice_dir();
    download_clip(manager, session, token, events, clip, folder);
}

/// Download the video `file_id` into the video folder. The answer is
/// `VideoReady`, or `VideoFailed` when no row has the handle, or when the
/// download or the write failed. A file of an earlier download of this run
/// answers at once. A second request for a video that downloads now gets
/// the answer of the first.
fn download_video(
    manager: &Manager<SqliteStore, Registered>,
    session: &Arc<Session>,
    token: u64,
    events: &EventTx,
    file_id: i32,
) {
    let clip = Clip::video(ProtocolId::Signal, file_id);
    let folder = super::path::video_dir();
    download_clip(manager, session, token, events, clip, folder);
}

/// The steps of one download for a player. Only a video has the guard
/// against a second request, and only a video uses its earlier file again.
fn download_clip<Refused>(
    manager: &Manager<SqliteStore, Registered>,
    session: &Arc<Session>,
    token: u64,
    events: &EventTx,
    clip: Clip,
    folder: Result<std::path::PathBuf, Refused>,
) {
    let video = clip.kind == ClipKind::Video;
    let pointer = if video {
        session.media().video(clip.file_id)
    } else {
        session.media().voice(clip.file_id)
    };
    let (Some(pointer), Ok(dir)) = (pointer, folder) else {
        clip.refuse(events);
        return;
    };
    if video && !session.media().start_video(clip.file_id) {
        return;
    }
    let manager = manager.clone();
    let session = Arc::clone(session);
    let events = events.clone();
    tokio::spawn(async move {
        let _permit = Arc::clone(&session.downloads).acquire_owned().await.ok();
        let stored = clip
            .store(&dir, video, || async {
                manager.get_attachment(&pointer).await.map_err(|_| ())
            })
            .await;
        if video {
            session.media().end_video(clip.file_id);
        }
        // The message can go away during the download. Then its file goes too.
        let kept = if video {
            session.media().video(clip.file_id).is_some()
        } else {
            session.media().voice(clip.file_id).is_some()
        };
        if !kept && thinwire_protocol::voice_files::remove(&dir, clip.file_id).is_err() {
            tracing::warn!("the media file of a deleted message could not be deleted");
        }
        let stored = if kept {
            stored
        } else {
            Err(thinwire_protocol::voice_files::StoreError)
        };
        if session.is_current(token) {
            clip.answer(&events, stored);
        }
    });
}

// region: disappearing messages and deleted chats

/// The timers of the messages, with the thread of each message for the
/// delete in the store.
type Expiry = super::expire::ExpiryBook<Thread>;

/// This account: its ACI, and its phone number (`+` and digits).
#[derive(Clone, Copy)]
struct Own<'a> {
    aci: &'a str,
    number: &'a str,
}

/// The timer of a message in milliseconds, and the start that a sync
/// transcript gives. `None` for a message with no timer.
fn timer_of(content: &Content) -> Option<(u64, Option<u64>)> {
    use presage::libsignal_service::proto::sync_message::Content as SyncContent;
    match &content.body {
        ContentBody::DataMessage(data) => Some((super::expire::timer_ms(data.expire_timer)?, None)),
        ContentBody::SynchronizeMessage(sync) => match sync.content.as_ref() {
            Some(SyncContent::Sent(sent)) => {
                let timer = super::expire::timer_ms(sent.message.as_ref()?.expire_timer)?;
                Some((timer, sent.expiration_start_timestamp))
            }
            _ => None,
        },
        _ => None,
    }
}

/// The content is a chat line: a reaction or a timer change is not.
fn shows_row(content: &Content) -> bool {
    row_and_message(
        content,
        &HashMap::new(),
        &HashMap::new(),
        thinwire_protocol::Arrival::History,
        None,
    )
    .is_some()
}

/// A message of `target` with a timer, and when that timer starts.
fn track(
    book: &mut Expiry,
    content: &Content,
    target: Thread,
    start: impl FnOnce(u64, Option<u64>) -> Option<u64>,
) {
    let Some((timer_ms, transcript)) = timer_of(content).filter(|_| shows_row(content)) else {
        return;
    };
    let chat = thread_chat_id(&target);
    let (sent, id) = content_history_key(content);
    book.add(super::expire::Timed {
        chat,
        id,
        sent,
        timer_ms,
        start: start(sent, transcript),
        target,
    });
}

/// A live message with a timer. An own message starts its timer now. A
/// message of another person starts it when its chat is read: at once when
/// the chat is open.
fn track_live(book: &mut Expiry, content: &Content, viewed: Option<&str>, now: u64) {
    let Ok(target) = Thread::try_from(content) else {
        return;
    };
    let inbound = matches!(&content.body, ContentBody::DataMessage(_));
    let open = viewed == Some(thread_chat_id(&target).as_str());
    track(book, content, target, |sent, transcript| {
        if inbound {
            open.then_some(now)
        } else {
            Some(super::expire::stored_start(sent, transcript))
        }
    });
}

/// The newest messages of each chat that a link looks at for a message with
/// no timer record: the app can stop between the message and its record.
const RECENT_MESSAGES: u64 = 20;

/// Read the timers at a link. A message whose timer ended while the app was
/// closed leaves the store.
///
/// The store has one record for each message with a timer. The first link of
/// a version with these records looks at every stored message, and there a
/// message of another person counts from its sent time, because no record
/// says when it was read. A later link looks at the newest messages only:
/// a message of another person with no record there was not read.
async fn load_expiry(store: &SqliteStore, url: &str, book: &mut Expiry, own_aci: &str, now: u64) {
    let Ok(ready) = load_timers(url, book).await else {
        // With no records, a look at every message would take away messages
        // that wait for a read. The next link reads the records again.
        tracing::warn!("signal could not read the timers of disappearing messages");
        return;
    };
    let mut threads = Vec::new();
    if let Ok(contacts) = store.contacts().await {
        for contact in contacts.flatten() {
            threads.push(Thread::Contact(ServiceId::Aci(contact.uuid.into())));
        }
    }
    if let Ok(groups) = store.groups().await {
        for (key, _) in groups.flatten() {
            threads.push(Thread::Group(key));
        }
    }
    for thread in threads {
        let mut range = presage::store::MessagesQueryParams::from(..);
        if ready {
            range = range.limit(RECENT_MESSAGES);
        }
        let Ok(messages) = store.messages(&thread, range).await else {
            continue;
        };
        for content in messages.flatten() {
            // The store keeps a message that this app sent as a data message
            // of this account. Its thread is the one that has it, not the
            // one of its sender.
            let inbound = matches!(&content.body, ContentBody::DataMessage(_))
                && contact_id(&content.metadata.sender) != own_aci;
            track(book, &content, thread.clone(), |sent, transcript| {
                (!(ready && inbound)).then(|| super::expire::stored_start(sent, transcript))
            });
        }
    }
    let mut store = store.clone();
    for due in book.take_due(now) {
        delete_expired(&mut store, &due).await;
    }
    save_timers(url, book, !ready).await;
}

async fn delete_expired(store: &mut SqliteStore, due: &super::expire::Timed<Thread>) {
    if store.delete_message(&due.target, due.sent).await.is_err() {
        tracing::warn!("signal could not delete a disappearing message");
    }
}

/// The name of a thread in a timer record: the service id of a person, or
/// the master key of a group. The store is encrypted and has both already.
fn thread_name(thread: &Thread) -> String {
    match thread {
        Thread::Contact(id) => format!("c:{}", id.service_id_string()),
        Thread::Group(key) => format!("g:{}", super::group::hex(key)),
    }
}

fn thread_of_name(name: &str) -> Option<Thread> {
    match name.split_once(':')? {
        ("c", id) => ServiceId::parse_from_service_id_string(id).map(Thread::Contact),
        ("g", hex) => {
            if hex.len() != 64 || !hex.is_ascii() {
                return None;
            }
            let mut key = [0_u8; 32];
            for (index, byte) in key.iter_mut().enumerate() {
                *byte = u8::from_str_radix(hex.get(index * 2..index * 2 + 2)?, 16).ok()?;
            }
            Some(Thread::Group(key))
        }
        _ => None,
    }
}

/// Read the timer records into `book`. `true` when an earlier link looked at
/// every stored message.
async fn load_timers(url: &str, book: &mut Expiry) -> Result<bool, ()> {
    let pool = open_kv_write(url).await?;
    let read: Result<(Vec<Vec<u8>>, bool), ()> = async {
        let rows: Vec<Vec<u8>> =
            sqlx::query_scalar("SELECT value FROM kv WHERE substr(key, 1, length(?1)) = ?1")
                .bind(super::expire::TIMER_KEY)
                .fetch_all(&pool)
                .await
                .map_err(|_| ())?;
        let ready: Option<Vec<u8>> = sqlx::query_scalar("SELECT value FROM kv WHERE key = ?")
            .bind(super::expire::READY_KEY)
            .fetch_optional(&pool)
            .await
            .map_err(|_| ())?;
        Ok((rows, ready.is_some()))
    }
    .await;
    pool.close().await;
    let (rows, ready) = read?;
    for message in rows
        .iter()
        .filter_map(|row| super::expire::decode(row, thread_of_name))
    {
        book.load(message);
    }
    Ok(ready)
}

/// Write the changes of `book`. `ready` also writes that every stored
/// message had its look. After a failure, the next call writes them again.
async fn save_timers(url: &str, book: &mut Expiry, ready: bool) {
    if book.changes().is_empty() && !ready {
        return;
    }
    if write_timers(url, book, ready).await.is_ok() {
        book.saved();
    } else {
        tracing::warn!("signal could not save the timers of disappearing messages");
    }
}

async fn write_timers(url: &str, book: &Expiry, ready: bool) -> Result<(), ()> {
    const PUT: &str = "INSERT OR REPLACE INTO kv (key, value) VALUES (?, ?)";
    let pool = open_kv_write(url).await?;
    let wrote: Result<(), sqlx::Error> = async {
        let mut changes = pool.begin().await?;
        for (key, change) in book.changes() {
            let query =
                match change {
                    super::expire::Change::Put(message) => sqlx::query(PUT)
                        .bind(key.as_str())
                        .bind(super::expire::encode(
                            message,
                            &thread_name(&message.target),
                        )),
                    super::expire::Change::Remove => {
                        sqlx::query("DELETE FROM kv WHERE key = ?").bind(key.as_str())
                    }
                };
            query.execute(&mut *changes).await?;
        }
        if ready {
            sqlx::query(PUT)
                .bind(super::expire::READY_KEY)
                .bind(b"1".as_slice())
                .execute(&mut *changes)
                .await?;
        }
        changes.commit().await
    }
    .await;
    pool.close().await;
    wrote.map_err(|_| ())
}

/// The files of messages that are gone leave the disk. The window hears of
/// the remove first and stops a clip that plays. Windows refuses the delete
/// of an open file, so a file that stays gets some more tries. The next
/// start empties both folders in each case.
fn drop_media(session: &Session, message_ids: &[String]) {
    const TRIES: u32 = 5;
    let files = session.media().forget(message_ids);
    let dirs: Vec<std::path::PathBuf> = [super::path::voice_dir(), super::path::video_dir()]
        .into_iter()
        .flatten()
        .collect();
    if files.is_empty() || dirs.is_empty() {
        return;
    }
    tokio::spawn(async move {
        for _ in 0..TRIES {
            let (files, dirs) = (files.clone(), dirs.clone());
            let gone = tokio::task::spawn_blocking(move || {
                let mut gone = true;
                for dir in &dirs {
                    for file_id in &files {
                        gone &= thinwire_protocol::voice_files::remove(dir, *file_id).is_ok();
                    }
                }
                gone
            })
            .await;
            if matches!(gone, Ok(true)) {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
        tracing::warn!("the media file of a deleted message could not be deleted");
    });
}

/// The sleep until the next due message, or no end.
async fn until_due(at: Option<u64>) {
    let Some(at) = at else {
        return std::future::pending().await;
    };
    let now = unix_now_millis().unwrap_or(at);
    tokio::time::sleep(std::time::Duration::from_millis(at.saturating_sub(now))).await;
}

/// The messages whose timer ended leave the store and the window. The row of
/// each chat shows its newest message that stays. Returns the row ids.
#[allow(
    clippy::too_many_arguments,
    reason = "an expiry refreshes the inbox row from the same maps as a live envelope"
)]
async fn expire_due(
    store: &SqliteStore,
    events: &EventTx,
    book: &mut Expiry,
    names: &HashMap<String, String>,
    group_titles: &HashMap<String, String>,
    rows: &mut HashMap<String, Conversation>,
    unread: &HashMap<String, u32>,
    own_aci: &str,
    now: u64,
) -> Vec<String> {
    let mut store = store.clone();
    let mut gone = Vec::new();
    let mut chats: Vec<(String, Thread, Vec<String>)> = Vec::new();
    for due in book.take_due(now) {
        delete_expired(&mut store, &due).await;
        // An own message has two row ids.
        let ids = match super::react::target_of(&due.id) {
            Some((millis, Some(author))) => super::react::row_ids(millis, author, own_aci),
            _ => vec![due.id],
        };
        gone.extend(ids.iter().cloned());
        match chats.iter_mut().find(|(chat, _, _)| *chat == due.chat) {
            Some((_, _, known)) => known.extend(ids),
            None => chats.push((due.chat, due.target, ids)),
        }
    }
    for (chat, thread, ids) in chats {
        let _ = events.send(AdapterEvent::MessagesRemoved {
            protocol: ProtocolId::Signal,
            conversation_id: chat.clone(),
            message_ids: ids,
        });
        refresh_preview(
            &store,
            events,
            &chat,
            &thread,
            names,
            group_titles,
            rows,
            unread,
        )
        .await;
    }
    gone
}

/// The row of `chat` shows the newest message that the store still has, or
/// no preview.
#[allow(
    clippy::too_many_arguments,
    reason = "the row comes from the same maps as a live envelope"
)]
async fn refresh_preview(
    store: &SqliteStore,
    events: &EventTx,
    chat: &str,
    thread: &Thread,
    names: &HashMap<String, String>,
    group_titles: &HashMap<String, String>,
    rows: &mut HashMap<String, Conversation>,
    unread: &HashMap<String, u32>,
) {
    let Some(row) = rows.get(chat).cloned() else {
        return;
    };
    let newest = match store
        .messages(
            thread,
            presage::store::MessagesQueryParams::from(..).limit(HISTORY_PAGE as u64),
        )
        .await
    {
        Ok(messages) => messages.flatten().find_map(|content| {
            row_and_message(
                &content,
                names,
                group_titles,
                thinwire_protocol::Arrival::History,
                None,
            )
        }),
        Err(_) => return,
    };
    let preview = newest.map(|(_, message)| message.body).unwrap_or_default();
    if preview != row.preview {
        emit_refreshed_row(events, rows, unread, Conversation { preview, ..row });
    }
}

/// The person with the phone number `number`: this account, or the one
/// contact that has it. `None` when no contact or more than one has it: a
/// delete must not guess.
async fn person_with_number(store: &SqliteStore, own: Own<'_>, number: &str) -> Option<ServiceId> {
    if number.is_empty() {
        return None;
    }
    if number == own.number {
        return service_id_of(own.aci);
    }
    let mut found = store
        .contacts()
        .await
        .ok()?
        .flatten()
        .filter(|contact| {
            contact
                .phone_number
                .as_ref()
                .is_some_and(|phone| phone.to_string() == number)
        })
        .map(|contact| ServiceId::Aci(contact.uuid.into()));
    let person = found.next()?;
    found.next().is_none().then_some(person)
}

/// The chat id and the thread that a conversation identifier names.
async fn conversation_target(
    store: &SqliteStore,
    own: Own<'_>,
    identifier: Option<&presage::libsignal_service::proto::ConversationIdentifier>,
) -> Option<(String, Thread)> {
    use presage::libsignal_service::proto::conversation_identifier::Identifier;
    match identifier?.identifier.as_ref()? {
        Identifier::ThreadServiceId(text) => {
            let service_id = ServiceId::parse_from_service_id_string(text)?;
            Some((contact_id(&service_id), Thread::Contact(service_id)))
        }
        Identifier::ThreadServiceIdBinary(bytes) => {
            let service_id = ServiceId::parse_from_service_id_binary(bytes)?;
            Some((contact_id(&service_id), Thread::Contact(service_id)))
        }
        Identifier::ThreadGroupId(group) => {
            let groups = store.groups().await.ok()?;
            groups.flatten().find_map(|(key, _)| {
                (group_identifier(&key).as_slice() == group.as_slice())
                    .then(|| (super::group::group_id(&key), Thread::Group(key)))
            })
        }
        Identifier::ThreadE164(number) => {
            let person = person_with_number(store, own, number).await?;
            Some((contact_id(&person), Thread::Contact(person)))
        }
    }
}

/// The group id that Signal derives from a master key.
fn group_identifier(master_key: &[u8; 32]) -> [u8; 32] {
    use presage::libsignal_service::zkgroup::groups::{GroupMasterKey, GroupSecretParams};
    GroupSecretParams::derive_from_master_key(GroupMasterKey::new(*master_key))
        .get_group_identifier()
}

/// The author and the sent time of an addressable message.
async fn addressable_target(
    store: &SqliteStore,
    own: Own<'_>,
    message: &presage::libsignal_service::proto::AddressableMessage,
) -> Option<(String, u64)> {
    use presage::libsignal_service::proto::addressable_message::Author;
    let author = match message.author.as_ref()? {
        Author::AuthorServiceId(text) => ServiceId::parse_from_service_id_string(text)?,
        Author::AuthorServiceIdBinary(bytes) => ServiceId::parse_from_service_id_binary(bytes)?,
        Author::AuthorE164(number) => person_with_number(store, own, number).await?,
    };
    Some((contact_id(&author), message.sent_timestamp?))
}

/// The newest stored message of a thread, by sent time.
async fn newest_stored(store: &SqliteStore, thread: &Thread) -> Option<u64> {
    store
        .messages(
            thread,
            presage::store::MessagesQueryParams::from(..).limit(1),
        )
        .await
        .ok()?
        .flatten()
        .next()
        .map(|content| content_millis(&content))
}

/// Delete the stored messages of a thread that were sent at `bound` or
/// before. Returns the author and the sent time of each deleted message.
async fn delete_thread_until(
    store: &mut SqliteStore,
    thread: &Thread,
    bound: u64,
) -> Vec<(String, u64)> {
    let Ok(messages) = store.messages(thread, ..=bound).await else {
        return Vec::new();
    };
    let keys: Vec<(String, u64)> = messages
        .flatten()
        .map(|content| {
            (
                contact_id(&content.metadata.sender),
                content_millis(&content),
            )
        })
        .collect();
    let mut deleted = Vec::with_capacity(keys.len());
    for (author, millis) in keys {
        if store.delete_message(thread, millis).await.is_ok() {
            deleted.push((author, millis));
        }
    }
    deleted
}

/// Messages that left one chat: the author and the sent time of each.
struct Removed {
    chat: String,
    thread: Thread,
    messages: Vec<(String, u64)>,
}

/// The row ids of `messages`, with both ids of an own message.
fn rows_of(messages: &[(String, u64)], own_aci: &str) -> Vec<String> {
    messages
        .iter()
        .flat_map(|(author, millis)| super::react::row_ids(*millis, author, own_aci))
        .collect()
}

/// What a delete on another device changed.
#[derive(Default)]
struct DeleteOutcome {
    /// Chats that left the chat list.
    chats: Vec<String>,
    /// Chats that keep their row and lost messages: their row shows the
    /// newest message that stays.
    removed: Vec<Removed>,
    /// The row ids of the messages of the chats that left.
    gone: Vec<String>,
    /// The deleted-chat marks changed and must be saved.
    marks_changed: bool,
}

/// Send the remove of `messages` to the window.
fn emit_removed(events: &EventTx, chat: &str, messages: &[(String, u64)], own_aci: &str) {
    let ids = rows_of(messages, own_aci);
    if !ids.is_empty() {
        let _ = events.send(AdapterEvent::MessagesRemoved {
            protocol: ProtocolId::Signal,
            conversation_id: chat.to_string(),
            message_ids: ids,
        });
    }
}

/// A delete that the user made on another device (a sync message): single
/// messages, the messages of a chat, or a whole chat. A deleted chat leaves
/// the store and the chat list until a newer message comes. A chat that
/// has a message newer than the delete keeps its row and that message.
async fn apply_delete_for_me(
    store: &SqliteStore,
    events: &EventTx,
    content: &Content,
    marks: &mut super::chat_delete::DeletedChats,
    own: Own<'_>,
    now: u64,
) -> DeleteOutcome {
    use presage::libsignal_service::proto::sync_message::Content as SyncContent;
    let mut outcome = DeleteOutcome::default();
    let ContentBody::SynchronizeMessage(sync) = &content.body else {
        return outcome;
    };
    let Some(SyncContent::DeleteForMe(delete)) = sync.content.as_ref() else {
        return outcome;
    };
    let mut store = store.clone();
    for deletes in &delete.message_deletes {
        let Some((chat, thread)) =
            conversation_target(&store, own, deletes.conversation.as_ref()).await
        else {
            continue;
        };
        let mut messages: Vec<(String, u64)> = Vec::new();
        for message in &deletes.messages {
            if let Some((author, millis)) = addressable_target(&store, own, message).await {
                // Presage deleted the messages that it could find. It does
                // not look up a phone number.
                if store.delete_message(&thread, millis).await.is_err() {
                    tracing::warn!("signal could not delete a message");
                }
                messages.push((author, millis));
            }
        }
        emit_removed(events, &chat, &messages, own.aci);
        outcome.removed.push(Removed {
            chat,
            thread,
            messages,
        });
    }
    for chat_delete in &delete.conversation_deletes {
        let Some((chat, thread)) =
            conversation_target(&store, own, chat_delete.conversation.as_ref()).await
        else {
            continue;
        };
        let named = chat_delete
            .most_recent_messages
            .iter()
            .chain(&chat_delete.most_recent_non_expiring_messages)
            .map(|message| message.sent_timestamp);
        let bound = super::chat_delete::delete_bound(named).unwrap_or(now);
        let messages = delete_thread_until(&mut store, &thread, bound).await;
        let full = chat_delete.is_full_delete != Some(false);
        if full && newest_stored(&store, &thread).await.is_none() {
            outcome.gone.extend(rows_of(&messages, own.aci));
            remove_chat(events, marks, &mut outcome, chat, bound);
        } else {
            emit_removed(events, &chat, &messages, own.aci);
            outcome.removed.push(Removed {
                chat,
                thread,
                messages,
            });
        }
    }
    // A local-only delete names a chat with no real message. A chat that
    // has a stored message keeps it and its row.
    for chat_delete in &delete.local_only_conversation_deletes {
        let Some((chat, thread)) =
            conversation_target(&store, own, chat_delete.conversation.as_ref()).await
        else {
            continue;
        };
        if newest_stored(&store, &thread).await.is_none() {
            remove_chat(events, marks, &mut outcome, chat, now);
        }
    }
    outcome
}

/// The chat leaves the chat list, with a mark up to `bound`.
fn remove_chat(
    events: &EventTx,
    marks: &mut super::chat_delete::DeletedChats,
    outcome: &mut DeleteOutcome,
    chat: String,
    bound: u64,
) {
    marks.mark(&chat, bound);
    outcome.marks_changed = true;
    let _ = events.send(AdapterEvent::ConversationRemoved {
        protocol: ProtocolId::Signal,
        id: chat.clone(),
    });
    outcome.chats.push(chat);
}

/// A message that another person deleted for everyone, or that this
/// account deleted on another device. Presage keeps an empty row in the
/// store, and the window drops the message.
fn emit_remote_delete(events: &EventTx, content: &Content, own_aci: &str) -> Option<Removed> {
    let target = data_of(content)
        .and_then(|data| data.delete.as_ref())
        .and_then(|delete| delete.target_sent_timestamp)?;
    let chat = live_chat_id(content)?;
    let thread = Thread::try_from(content).ok()?;
    let messages = vec![(contact_id(&content.metadata.sender), target)];
    emit_removed(events, &chat, &messages, own_aci);
    Some(Removed {
        chat,
        thread,
        messages,
    })
}

/// Messages left a chat that keeps its row. An unread message of this run
/// leaves the unread count, and the row shows the newest message that stays.
#[allow(
    clippy::too_many_arguments,
    reason = "the row comes from the same maps as a live envelope"
)]
async fn after_removed(
    store: &SqliteStore,
    events: &EventTx,
    removed: &Removed,
    read_book: &mut super::read_sync::ReadBook,
    names: &HashMap<String, String>,
    group_titles: &HashMap<String, String>,
    rows: &mut HashMap<String, Conversation>,
    unread: &mut HashMap<String, u32>,
) {
    let gone = removed
        .messages
        .iter()
        .filter(|(author, millis)| read_book.remove(&removed.chat, author, *millis))
        .count();
    if gone > 0 {
        let count = unread.get(&removed.chat).copied().unwrap_or(0);
        let count = count.saturating_sub(u32::try_from(gone).unwrap_or(u32::MAX));
        unread.insert(removed.chat.clone(), count);
        if let Some(row) = rows.get_mut(&removed.chat)
            && row.unread != count
        {
            row.unread = count;
            emit_conversation(events, row.clone());
        }
    }
    refresh_preview(
        store,
        events,
        &removed.chat,
        &removed.thread,
        names,
        group_titles,
        rows,
        unread,
    )
    .await;
}

async fn read_deleted_chats(url: &str) -> super::chat_delete::DeletedChats {
    let Ok(pool) = open_kv_write(url).await else {
        return super::chat_delete::DeletedChats::default();
    };
    let value: Option<Vec<u8>> = sqlx::query_scalar("SELECT value FROM kv WHERE key = ?")
        .bind(super::chat_delete::MARKS_KEY)
        .fetch_optional(&pool)
        .await
        .ok()
        .flatten();
    pool.close().await;
    value
        .map(|bytes| super::chat_delete::DeletedChats::decode(&bytes))
        .unwrap_or_default()
}

async fn write_deleted_chats(url: &str, marks: &super::chat_delete::DeletedChats) {
    let Ok(pool) = open_kv_write(url).await else {
        tracing::warn!("signal could not save the deleted chats");
        return;
    };
    let wrote = sqlx::query("INSERT OR REPLACE INTO kv (key, value) VALUES (?, ?)")
        .bind(super::chat_delete::MARKS_KEY)
        .bind(marks.encode())
        .execute(&pool)
        .await
        .is_ok();
    pool.close().await;
    if !wrote {
        tracing::warn!("signal could not save the deleted chats");
    }
}

/// A chat with no delete mark shows. A deleted chat shows again only when
/// the store has a message newer than the delete: then its mark goes. Else
/// the row stays out of the list.
async fn keep_deleted_chat(
    store: &SqliteStore,
    events: &EventTx,
    marks: &mut super::chat_delete::DeletedChats,
    chat: &str,
    thread: &Thread,
) -> bool {
    if !marks.is_deleted(chat) {
        return true;
    }
    let newest = match store
        .messages(
            thread,
            presage::store::MessagesQueryParams::from(..).limit(1),
        )
        .await
    {
        Ok(messages) => messages
            .flatten()
            .next()
            .map(|content| content_millis(&content)),
        Err(_) => None,
    };
    if newest.is_some_and(|sent| !marks.hides(chat, sent)) {
        marks.unmark(chat);
        return true;
    }
    let _ = events.send(AdapterEvent::ConversationRemoved {
        protocol: ProtocolId::Signal,
        id: chat.to_string(),
    });
    false
}

/// A deleted chat leaves the state of this run.
fn forget_chat(
    session: &Session,
    chat: &str,
    rows: &mut HashMap<String, Conversation>,
    unread: &mut HashMap<String, u32>,
    known: &mut HashSet<String>,
    read_book: &mut super::read_sync::ReadBook,
    expiry: &mut Expiry,
) {
    rows.remove(chat);
    unread.remove(chat);
    known.remove(chat);
    read_book.clear(chat);
    expiry.forget_chat(chat);
    session.history_resume_map().remove(chat);
}

/// A message that the app sent has the timer of its chat, from its send
/// time. Presage put that timer on the message.
async fn track_own_send(
    manager: &Manager<SqliteStore, Registered>,
    session: &Session,
    expiry: &mut Expiry,
    chat: &str,
    own_aci: &str,
    millis: u64,
) {
    let Some(target) = thread_of(chat, session.group_key(chat).await) else {
        return;
    };
    let timer = manager
        .store()
        .expire_timer(&target)
        .await
        .ok()
        .flatten()
        .and_then(|(seconds, _)| super::expire::timer_ms(Some(seconds)));
    if let Some(timer_ms) = timer {
        // The id of the stored message, so a page of the store finds it.
        expiry.add(super::expire::Timed {
            chat: chat.to_string(),
            id: signal_message_id(millis, own_aci),
            sent: millis,
            timer_ms,
            start: Some(millis),
            target,
        });
    }
}

// endregion

fn fail(events: &EventTx, detail: &str) {
    emit_status(events, ProtocolId::Signal, AdapterStatus::Error, detail);
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};
    use std::sync::Arc;

    use presage::libsignal_service::content::{Content, GroupContextV2, Metadata};
    use presage::libsignal_service::prelude::Uuid;
    use presage::libsignal_service::protocol::DeviceId;
    use presage::libsignal_service::protocol::ServiceId;

    use super::super::path::RETAINED_DIR;
    use super::*;

    /// A message for a group has the key and the revision of the group.
    /// With no context, each member gets a one-to-one message.
    #[test]
    fn a_group_message_has_the_context_of_its_group() {
        let message = DataMessage {
            body: Some("hello".into()),
            ..Default::default()
        };
        let sent = with_group_context(message, &[7; 32], 3);
        assert_eq!(
            sent.group_v2,
            Some(GroupContextV2 {
                master_key: Some(vec![7; 32]),
                revision: Some(3),
                ..Default::default()
            })
        );
        assert_eq!(sent.body.as_deref(), Some("hello"));
    }

    /// After a new link, the phone sends its contacts. The chat list shows
    /// them at once, not at the next start.
    /// An unlink of the user deletes the live session and a pending link
    /// file, with their SQLite side files. The previous accounts stay.
    #[test]
    fn an_unlink_deletes_the_live_session_and_keeps_retained() {
        let dir = std::env::temp_dir().join(format!(
            "thinwire-signal-unlink-{}-{}",
            std::process::id(),
            unix_now_millis().unwrap_or_default()
        ));
        let root = dir.as_path();
        let live = sqlite_store_path(root);
        let pending = pending_store_path(root);
        let retained = root.join(RETAINED_DIR).join("old");
        std::fs::create_dir_all(&retained).expect("retained");
        let kept = sqlite_store_path(&retained);
        let mut files = vec![live.clone(), pending.clone()];
        for base in [&live, &pending] {
            files.push(sqlite_sidecar(base, "-wal"));
            files.push(sqlite_sidecar(base, "-shm"));
        }
        for file in files.iter().chain([&kept]) {
            std::fs::write(file, b"x").expect("write");
        }
        assert!(delete_live_session_in(root));
        for file in &files {
            assert!(!file.exists(), "{}", file.display());
        }
        assert!(kept.exists(), "a previous account stays");
        // Nothing is left to delete: the call still succeeds.
        assert!(delete_live_session_in(root));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_contacts_sync_refreshes_the_chat_list() {
        let src = include_str!("live.rs");
        let at = src
            .find("matches!(item, Some(Received::Contacts)) || storage_sync")
            .expect("the receive loop reads the contacts and the storage sync");
        let after = &src[at..];
        let refresh = after.find("refresh_chat_list(").expect("refresh");
        let loaded = after.find("emit_chat_list_loaded(").expect("list loaded");
        let content = after
            .find("Some(Received::Content(content))")
            .expect("content");
        assert!(refresh < loaded && loaded < content);
        let job = &src[src
            .find("Some(WorkerJob::Refresh) =>")
            .expect("refresh job")..];
        assert!(
            job.find("refresh_chat_list(") < job.find("Some(WorkerJob::Viewed"),
            "the refresh job uses the same code"
        );
    }

    /// A read on the phone lowers the count of the chat to the messages that
    /// stay unread. The sender comes as text or as 16 bytes.
    #[test]
    fn a_read_on_the_phone_lowers_the_unread_count() {
        use presage::libsignal_service::proto::SyncMessage;
        use presage::libsignal_service::proto::sync_message::Read;

        let ada = Uuid::from_u128(0x7777);
        let id = ada.to_string();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut unread = HashMap::new();
        let mut rows = HashMap::new();
        let mut known = HashSet::new();
        let mut book = super::super::read_sync::ReadBook::default();
        for millis in [1_000, 2_000, 3_000] {
            let content = envelope_at(ada, "hi", millis);
            let chat = live_chat_id(&content).expect("chat");
            let before = unread.get(&chat).copied().unwrap_or(0);
            emit_incoming(
                &tx,
                &content,
                &HashMap::new(),
                &HashMap::new(),
                &mut known,
                &mut unread,
                None,
                &mut rows,
                None,
            );
            let after = unread.get(&chat).copied().unwrap_or(0);
            note_unread(&mut book, &content, &chat, before, after);
        }
        assert_eq!(unread.get(&id), Some(&3));
        while rx.try_recv().is_ok() {}

        let sync = |read: Read| {
            let mut content = envelope_at(Uuid::nil(), "x", 9_000);
            content.body = ContentBody::SynchronizeMessage(SyncMessage {
                read: vec![read],
                ..SyncMessage::default()
            });
            content
        };
        let count = |rx: &mut tokio::sync::mpsc::UnboundedReceiver<AdapterEvent>| {
            let mut counts = Vec::new();
            while let Ok(event) = rx.try_recv() {
                if let AdapterEvent::ConversationUpsert { conversation } = event {
                    assert_eq!(conversation.id, id);
                    counts.push(conversation.unread);
                }
            }
            counts
        };
        apply_read_sync(
            &tx,
            &sync(Read {
                sender_aci: Some(id.clone()),
                timestamp: Some(2_000),
                sender_aci_binary: None,
            }),
            &mut book,
            &mut unread,
            &mut rows,
        );
        assert_eq!(count(&mut rx), vec![1], "the newest message stays unread");
        apply_read_sync(
            &tx,
            &sync(Read {
                sender_aci: None,
                timestamp: Some(3_000),
                sender_aci_binary: Some(ada.as_bytes().to_vec()),
            }),
            &mut book,
            &mut unread,
            &mut rows,
        );
        assert_eq!(count(&mut rx), vec![0]);
        assert_eq!(unread.get(&id), Some(&0));
        apply_read_sync(
            &tx,
            &sync(Read {
                sender_aci: Some(id.clone()),
                timestamp: Some(3_000),
                sender_aci_binary: None,
            }),
            &mut book,
            &mut unread,
            &mut rows,
        );
        assert!(count(&mut rx).is_empty(), "a second read changes nothing");
    }

    /// Only a storage manifest fetch asks for a new group list.
    #[test]
    fn a_storage_manifest_fetch_asks_for_a_storage_sync() {
        use presage::libsignal_service::proto::SyncMessage;
        use presage::libsignal_service::proto::sync_message::fetch_latest::Type;
        use presage::libsignal_service::proto::sync_message::{
            Content as SyncContent, FetchLatest,
        };

        let fetch = |kind: Type| {
            let mut content = envelope_at(Uuid::nil(), "x", 1);
            content.body = ContentBody::SynchronizeMessage(SyncMessage {
                content: Some(SyncContent::FetchLatest(FetchLatest {
                    r#type: Some(kind.into()),
                })),
                ..SyncMessage::default()
            });
            content
        };
        assert!(asks_storage_sync(&fetch(Type::StorageManifest)));
        assert!(!asks_storage_sync(&fetch(Type::LocalProfile)));
        assert!(!asks_storage_sync(&envelope_at(Uuid::nil(), "hello", 1)));
    }

    fn envelope_at(sender: Uuid, body: &str, millis: i64) -> Content {
        Content::from_body(
            DataMessage {
                body: Some(body.into()),
                ..Default::default()
            },
            Metadata {
                sender: ServiceId::Aci(sender.into()),
                destination: ServiceId::Aci(Uuid::nil().into()),
                sender_device: DeviceId::new(1).expect("device"),
                pni_verified: None,
                client_timestamp: chrono::DateTime::from_timestamp_millis(millis).expect("time"),
                server_timestamp: chrono::DateTime::from_timestamp_millis(millis).expect("time"),
                needs_receipt: false,
                unidentified_sender: false,
                was_plaintext: false,
                server_guid: None,
            },
        )
    }

    fn envelope(sender: Uuid, body: DataMessage) -> Content {
        Content::from_body(
            body,
            Metadata {
                sender: ServiceId::Aci(sender.into()),
                destination: ServiceId::Aci(Uuid::nil().into()),
                sender_device: DeviceId::new(1).expect("device"),
                pni_verified: None,
                client_timestamp: chrono::DateTime::from_timestamp_millis(1_700_000_000_000)
                    .expect("time"),
                server_timestamp: chrono::DateTime::from_timestamp_millis(1_700_000_000_000)
                    .expect("time"),
                needs_receipt: false,
                unidentified_sender: false,
                was_plaintext: false,
                server_guid: None,
            },
        )
    }

    /// The stored reactions of a page apply in time order: a later change
    /// of the same person wins. The row of the page gets the counts, also
    /// when its reaction came first in the page. A quote marks a reply.
    #[test]
    fn a_stored_page_counts_its_reactions_and_quotes() {
        use presage::libsignal_service::proto::data_message::{Quote, Reaction};
        let author = Uuid::from_u128(7);
        let target = envelope(
            author,
            DataMessage {
                body: Some("hi".into()),
                ..Default::default()
            },
        );
        let reaction = |emoji: &str, at: i64| {
            let mut content = envelope(
                Uuid::from_u128(8),
                DataMessage {
                    reaction: Some(Reaction {
                        emoji: Some(emoji.into()),
                        remove: Some(false),
                        target_author_aci: Some(author.to_string()),
                        target_sent_timestamp: Some(1_700_000_000_000),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            );
            content.metadata.client_timestamp =
                chrono::DateTime::from_timestamp_millis(at).expect("time");
            content
        };
        // Newest first, as a page can come.
        let page = vec![
            reaction("❤️", 1_700_000_002_000),
            reaction("👍", 1_700_000_001_000),
            target,
        ];
        let session = Session::new();
        session.set_own_aci(Uuid::from_u128(1).to_string());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let names = HashMap::from([(Uuid::from_u128(8).to_string(), "Ada".to_owned())]);
        emit_page_reactions(&tx, &session, &page, &names);
        let id = format!("1700000000000:{author}");
        let mut counts = None;
        while let Ok(event) = rx.try_recv() {
            if let AdapterEvent::MessageReactions {
                message_id,
                reactions,
                ..
            } = event
                && message_id == id
            {
                counts = Some(reactions);
            }
        }
        assert_eq!(
            counts,
            Some(vec![thinwire_protocol::Reaction {
                emoji: "❤️".into(),
                count: 1,
                mine: false,
                names: vec!["Ada".into()],
            }])
        );

        let reply = envelope(
            Uuid::from_u128(8),
            DataMessage {
                body: Some("yes".into()),
                quote: Some(Quote {
                    id: Some(1_700_000_000_000),
                    author_aci: Some(author.to_string()),
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
        assert_eq!(quote_of(&reply), Some(id));
    }

    fn events_for(content: &Content, names: &HashMap<String, String>) -> Vec<AdapterEvent> {
        events_for_view(content, names, None, &mut HashMap::new())
    }

    fn events_for_view(
        content: &Content,
        names: &HashMap<String, String>,
        viewed: Option<&str>,
        unread: &mut HashMap<String, u32>,
    ) -> Vec<AdapterEvent> {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut known = HashSet::new();
        let mut rows = HashMap::new();
        emit_incoming(
            &tx,
            content,
            names,
            &HashMap::new(),
            &mut known,
            unread,
            viewed,
            &mut rows,
            None,
        );
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        events
    }

    #[test]
    fn the_receive_stream_is_live_and_stored_messages_are_not() {
        let body = DataMessage {
            body: Some("hi".into()),
            ..Default::default()
        };
        let content = envelope(Uuid::from_u128(7), body);
        let names = HashMap::new();
        let arrival_of = |events: Vec<AdapterEvent>| {
            events.into_iter().find_map(|event| match event {
                AdapterEvent::MessageReceived { message } => Some(message.arrival),
                _ => None,
            })
        };
        assert_eq!(
            arrival_of(events_for(&content, &names)),
            Some(thinwire_protocol::Arrival::Live)
        );
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut rows = HashMap::new();
        emit_content(
            &tx,
            &content,
            &names,
            &HashMap::new(),
            &mut rows,
            None,
            None,
        );
        let mut stored = Vec::new();
        while let Ok(event) = rx.try_recv() {
            stored.push(event);
        }
        assert_eq!(
            arrival_of(stored),
            Some(thinwire_protocol::Arrival::History),
            "a stored message never notifies"
        );
    }

    /// A message with a link preview keeps its text: the preview is not an
    /// attachment, and the row is not dropped. A live row and a stored row
    /// show the same text. A message with only a preview shows its address.
    /// A message that this account sent from the phone shows the same way.
    #[test]
    fn a_message_with_a_link_preview_shows_its_text() {
        use presage::libsignal_service::proto::sync_message::{Content as SyncContent, Sent};
        use presage::libsignal_service::proto::{Preview, SyncMessage};

        const URL: &str = "https://www.youtube.com/watch?v=dQw4w9WgXcQ";
        let preview = || Preview {
            url: Some(URL.into()),
            title: Some("A video".into()),
            image: Some(presage::proto::AttachmentPointer {
                content_type: Some("image/jpeg".into()),
                size: Some(1_000),
                ..Default::default()
            }),
            ..Default::default()
        };
        let body = format!("watch this {URL}");
        let with_preview = envelope(
            Uuid::from_u128(7),
            DataMessage {
                body: Some(body.clone()),
                preview: vec![preview()],
                ..Default::default()
            },
        );
        let names = HashMap::new();
        let book = super::super::media::MediaBook::default();
        for arrival in [
            thinwire_protocol::Arrival::Live,
            thinwire_protocol::Arrival::History,
        ] {
            let (row, message) =
                row_and_message(&with_preview, &names, &HashMap::new(), arrival, Some(&book))
                    .expect("a row");
            assert_eq!(message.body, body);
            assert_eq!(row.preview, body);
            assert!(
                message.photo.is_none(),
                "the preview image is not the photo"
            );
        }
        assert!(
            book.take_jobs("00000000-0000-0000-0000-000000000007")
                .is_empty()
        );

        let mut stored = Vec::new();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        emit_content(
            &tx,
            &with_preview,
            &names,
            &HashMap::new(),
            &mut HashMap::new(),
            None,
            Some(&book),
        );
        while let Ok(event) = rx.try_recv() {
            stored.push(event);
        }
        assert!(
            stored.iter().any(|event| matches!(
                event,
                AdapterEvent::MessageReceived { message } if message.body == body
            )),
            "a stored page shows the message"
        );

        let only_preview = envelope(
            Uuid::from_u128(7),
            DataMessage {
                body: Some(String::new()),
                preview: vec![preview()],
                ..Default::default()
            },
        );
        let (_, message) = row_and_message(
            &only_preview,
            &names,
            &HashMap::new(),
            thinwire_protocol::Arrival::Live,
            None,
        )
        .expect("a row");
        assert_eq!(message.body, URL);

        let mut sent = envelope(Uuid::nil(), DataMessage::default());
        sent.body = ContentBody::SynchronizeMessage(SyncMessage {
            content: Some(SyncContent::Sent(Sent {
                destination_service_id: Some(Uuid::from_u128(7).to_string()),
                timestamp: Some(1_700_000_000_000),
                message: Some(DataMessage {
                    body: Some(body.clone()),
                    preview: vec![preview()],
                    ..Default::default()
                }),
                ..Default::default()
            })),
            ..SyncMessage::default()
        });
        let (_, message) = row_and_message(
            &sent,
            &names,
            &HashMap::new(),
            thinwire_protocol::Arrival::Live,
            None,
        )
        .expect("a sent row");
        assert_eq!(message.body, body);
        assert!(message.outbound);
    }

    /// A message with only an attachment is not dropped: it shows the label
    /// of the attachment. With the media book of the live account, a photo
    /// waits for its chat and a voice note gets a handle. A caption stays the
    /// body.
    #[test]
    fn an_attachment_message_shows_a_label_and_its_media() {
        let attachment = |content_type: &str, flags: u32| presage::proto::AttachmentPointer {
            content_type: Some(content_type.into()),
            flags: Some(flags),
            size: Some(1_000),
            ..Default::default()
        };
        let photo = envelope(
            Uuid::from_u128(7),
            DataMessage {
                attachments: vec![attachment("image/jpeg", 0)],
                ..Default::default()
            },
        );
        let book = super::super::media::MediaBook::default();
        let names = HashMap::new();
        let (_, message) = row_and_message(
            &photo,
            &names,
            &HashMap::new(),
            thinwire_protocol::Arrival::Live,
            Some(&book),
        )
        .expect("a row");
        assert_eq!(message.body, "[photo]");
        assert!(message.photo.is_none(), "the photo downloads later");
        assert_eq!(book.take_jobs(&message.conversation_id).len(), 1);

        let voice = envelope(
            Uuid::from_u128(7),
            DataMessage {
                body: Some("listen".into()),
                attachments: vec![attachment("audio/aac", 1)],
                ..Default::default()
            },
        );
        let (_, message) = row_and_message(
            &voice,
            &names,
            &HashMap::new(),
            thinwire_protocol::Arrival::Live,
            Some(&book),
        )
        .expect("a row");
        assert_eq!(message.body, "listen");
        let audio = message.audio.expect("audio");
        assert_eq!(
            audio.file_id(),
            super::super::media::voice_file_id(&message.id)
        );
        assert!(book.voice(audio.file_id()).is_some());

        // A previous number has no media book: the label only.
        let (_, label_only) = row_and_message(
            &voice,
            &names,
            &HashMap::new(),
            thinwire_protocol::Arrival::History,
            None,
        )
        .expect("a row");
        assert!(label_only.audio.is_none());
        let empty = envelope(Uuid::from_u128(7), DataMessage::default());
        assert!(
            row_and_message(
                &empty,
                &names,
                &HashMap::new(),
                thinwire_protocol::Arrival::Live,
                None
            )
            .is_none(),
            "no text and no attachment stays hidden"
        );
    }

    /// A video row has a handle and keeps its label. A GIF is a video. A
    /// sticker message is a row with "[sticker]", and its image waits for
    /// its chat. Before this change a sticker message did not show at all.
    /// A message that this account sent from the phone shows the same way.
    #[test]
    fn a_video_and_a_sticker_message_show_with_their_media() {
        use presage::libsignal_service::proto::SyncMessage;
        use presage::libsignal_service::proto::data_message::Sticker;
        use presage::libsignal_service::proto::sync_message::{Content as SyncContent, Sent};

        let attachment = |content_type: &str, flags: u32| presage::proto::AttachmentPointer {
            content_type: Some(content_type.into()),
            flags: Some(flags),
            size: Some(1_000),
            width: Some(640),
            height: Some(360),
            ..Default::default()
        };
        let book = super::super::media::MediaBook::default();
        let names = HashMap::new();
        let row = |content: &Content| {
            row_and_message(
                content,
                &names,
                &HashMap::new(),
                thinwire_protocol::Arrival::Live,
                Some(&book),
            )
        };
        for (flags, label) in [(0, "[video]"), (8, "[GIF]")] {
            let clip = envelope(
                Uuid::from_u128(7),
                DataMessage {
                    timestamp: Some(1_000 + u64::from(flags)),
                    attachments: vec![attachment("video/mp4", flags)],
                    ..Default::default()
                },
            );
            let (conversation, message) = row(&clip).expect("a row");
            assert_eq!(message.body, label);
            assert_eq!(conversation.preview, label);
            let video = message.video.expect("video");
            assert_eq!(video.size(), (640, 360));
            assert!(!video.is_note());
            assert!(book.video(video.file_id()).is_some());
        }

        let sticker = || DataMessage {
            sticker: Some(Sticker {
                data: Some(attachment("image/webp", 0)),
                emoji: Some("🙂".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let received = envelope(Uuid::from_u128(7), sticker());
        let (conversation, message) = row(&received).expect("a sticker row");
        assert_eq!(message.body, "[sticker]");
        assert_eq!(conversation.preview, "[sticker]");
        assert!(!message.outbound);
        let jobs = book.take_jobs(&message.conversation_id);
        assert_eq!(jobs.len(), 1, "the sticker image waits for its chat");
        assert!(jobs[0].sticker);

        let mut sent = envelope(Uuid::from_u128(7), DataMessage::default());
        sent.body = ContentBody::SynchronizeMessage(SyncMessage {
            content: Some(SyncContent::Sent(Sent {
                message: Some(sticker()),
                ..Default::default()
            })),
            ..Default::default()
        });
        let (_, message) = row(&sent).expect("a sent sticker row");
        assert_eq!(message.body, "[sticker]");
        assert!(message.outbound);
    }

    /// View-once media does not download and does not show: the row keeps
    /// its label, with no photo, no video, and no handle.
    #[test]
    fn view_once_media_keeps_its_label() {
        let attachment = |content_type: &str| presage::proto::AttachmentPointer {
            content_type: Some(content_type.into()),
            size: Some(1_000),
            ..Default::default()
        };
        let book = super::super::media::MediaBook::default();
        let names = HashMap::new();
        for (content_type, label) in [("image/jpeg", "[photo]"), ("video/mp4", "[video]")] {
            let once = envelope(
                Uuid::from_u128(7),
                DataMessage {
                    attachments: vec![attachment(content_type)],
                    is_view_once: Some(true),
                    ..Default::default()
                },
            );
            let (_, message) = row_and_message(
                &once,
                &names,
                &HashMap::new(),
                thinwire_protocol::Arrival::Live,
                Some(&book),
            )
            .expect("a row");
            assert_eq!(message.body, label);
            assert!(message.photo.is_none() && message.video.is_none());
            assert!(book.take_jobs(&message.conversation_id).is_empty());
            assert!(
                book.video(super::super::media::voice_file_id(&message.id))
                    .is_none()
            );
        }
    }

    /// A video download writes a private file in the video folder and
    /// gives its absolute path. The next request finds that file and does
    /// not download again. A download that fails leaves no file.
    #[tokio::test]
    async fn a_video_download_writes_one_private_file() {
        let dir =
            std::env::temp_dir().join(format!("thinwire-signal-video-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = Clip::video(ProtocolId::Signal, 7)
            .store(&dir, true, || async { Ok(b"ftyp-video".to_vec()) })
            .await
            .expect("stored");
        assert!(path.as_path().is_absolute());
        assert_eq!(std::fs::read(path.as_path()).expect("file"), b"ftyp-video");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let file = std::fs::metadata(path.as_path()).expect("file");
            assert_eq!(file.permissions().mode() & 0o777, 0o600);
            let folder = std::fs::metadata(&dir).expect("folder");
            assert_eq!(folder.permissions().mode() & 0o777, 0o700);
        }
        let again = Clip::video(ProtocolId::Signal, 7)
            .store(&dir, true, || async { panic!("no second download") })
            .await
            .expect("the same file");
        assert_eq!(again, path);
        assert!(
            Clip::video(ProtocolId::Signal, 8)
                .store(&dir, true, || async { Err(()) })
                .await
                .is_err()
        );
        assert!(
            Clip::video(ProtocolId::Signal, 9)
                .store(&dir, true, || async { Ok(Vec::new()) })
                .await
                .is_err()
        );
        assert_eq!(std::fs::read_dir(&dir).expect("folder").count(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn events_of(end: LinkedEnd) -> Vec<AdapterEvent> {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        publish_link_end(&tx, end);
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        events
    }

    fn account_ended(events: &[AdapterEvent]) -> bool {
        events.iter().any(|event| {
            matches!(
                event,
                AdapterEvent::AccountEnded {
                    protocol: ProtocolId::Signal
                }
            )
        })
    }

    /// #174 item 14: the phone removed this device. The worker emits
    /// `AccountEnded`, then `Unlinked`.
    #[test]
    fn a_phone_removed_device_ends_the_account() {
        use presage::libsignal_service::prelude::ServiceError;

        let removed = presage::Error::<std::io::Error>::ServiceError(ServiceError::Unauthorized);
        assert!(device_removed(&removed));
        let mut receive = ReceiveLoop::new();
        let mut seen = false;
        assert!(
            matches!(
                classify_open(&removed, true, &mut receive, &mut seen),
                OpenStop::Confirm
            ),
            "the first unauthorized open retries before deleting keys"
        );
        let network =
            presage::Error::<std::io::Error>::IoError(std::io::Error::other("connection reset"));
        assert!(matches!(
            classify_open(&network, true, &mut receive, &mut seen),
            OpenStop::Reconnect { .. }
        ));
        assert!(!seen, "another error clears the confirm");
        assert!(matches!(
            classify_open(&removed, true, &mut receive, &mut seen),
            OpenStop::Confirm
        ));
        assert!(matches!(
            classify_open(&removed, true, &mut receive, &mut seen),
            OpenStop::DeviceRemoved
        ));
        // Cancel moved the generation. The phone-removed error does not end
        // the account from this worker.
        assert!(matches!(
            classify_open(&removed, false, &mut receive, &mut seen),
            OpenStop::Superseded
        ));
        assert!(!seen);
        let events = events_of(LinkedEnd::DeviceRemoved);
        assert!(account_ended(&events), "{events:?}");
        assert!(events.iter().any(|event| matches!(
            event,
            AdapterEvent::Account {
                protocol: ProtocolId::Signal,
                state: AccountState::Unlinked,
            }
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            AdapterEvent::Status { detail, .. }
                if detail == thinwire_protocol::SIGNAL_DEVICE_REMOVED
        )));
    }

    /// One unauthorized open tells the row to check. It does not delete keys.
    #[tokio::test]
    async fn one_unauthorized_open_checks_the_link_and_keeps_the_keys() {
        use presage::libsignal_service::prelude::ServiceError;

        let path = std::env::temp_dir().join(format!(
            "thinwire-signal-check-{}-{}.sqlite",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        let _ = std::fs::remove_file(&path);
        let url = path.to_str().expect("temp path").to_string();
        let mut store = open_signal_store(&url).await.expect("store");
        let pool = open_test_pool(&url).await;
        sqlx::query("INSERT INTO kv (key, value) VALUES ('registration', ?)")
            .bind(REJECTED_REGISTRATION.as_bytes())
            .execute(&pool)
            .await
            .expect("registration");
        for (key, value) in [
            ("identity_keypair_aci", &[1u8][..]),
            ("sender_certificate", &[2u8][..]),
            ("master_key", &[3u8][..]),
        ] {
            sqlx::query("INSERT INTO kv (key, value) VALUES (?, ?)")
                .bind(key)
                .bind(value)
                .execute(&pool)
                .await
                .expect("device keys");
        }

        let removed = presage::Error::<std::io::Error>::ServiceError(ServiceError::Unauthorized);
        let mut receive = ReceiveLoop::new();
        let mut seen = false;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        match classify_open(&removed, true, &mut receive, &mut seen) {
            OpenStop::Confirm => publish_link_check(&tx),
            OpenStop::DeviceRemoved => {
                let _ = forget_rejected_registration(&mut store, &url).await;
            }
            OpenStop::Reconnect { .. } | OpenStop::Superseded => {
                panic!("one unauthorized open is a check");
            }
        }
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        assert!(
            events.iter().any(|event| matches!(
                event,
                AdapterEvent::Status {
                    protocol: ProtocolId::Signal,
                    status: AdapterStatus::Connecting,
                    detail,
                } if detail == thinwire_protocol::SIGNAL_LINK_CHECK
            )),
            "the row hears the check before the retry: {events:?}"
        );
        assert!(
            !account_ended(&events),
            "the first unauthorized open does not end the account: {events:?}"
        );
        assert!(seen, "the confirm mark stays for the next open");
        assert!(
            store.is_registered().await,
            "the registration row stays until a second unauthorized open"
        );
        let keys: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM kv WHERE key IN (?, ?, ?, ?)")
            .bind("registration")
            .bind("identity_keypair_aci")
            .bind("sender_certificate")
            .bind("master_key")
            .fetch_one(&pool)
            .await
            .expect("keys");
        assert_eq!(
            keys, 4,
            "one unauthorized open does not wipe the device keys"
        );

        pool.close().await;
        store.close().await.ok();
        let _ = std::fs::remove_file(&path);
    }

    /// A confirm open that succeeds puts the linked line back. It is not removal.
    #[test]
    fn a_successful_confirm_open_restores_the_linked_line() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        publish_link_ready(&tx);
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        assert!(events.iter().any(|event| matches!(
            event,
            AdapterEvent::Account {
                protocol: ProtocolId::Signal,
                state: AccountState::Linked,
            }
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            AdapterEvent::Status {
                protocol: ProtocolId::Signal,
                status: AdapterStatus::Ready,
                detail,
            } if detail == LINKED_READY
        )));
        assert!(!account_ended(&events), "{events:?}");
        assert!(events.iter().all(|event| !matches!(
            event,
            AdapterEvent::Status { detail, .. }
                if detail == thinwire_protocol::SIGNAL_LINK_CHECK
                    || detail == thinwire_protocol::SIGNAL_DEVICE_REMOVED
        )));
    }

    /// The confirm open waits the first reconnect backoff.
    #[tokio::test]
    async fn the_confirm_open_waits_before_it_runs() {
        let session = Session::new();
        let (token, _wake) = session.begin_attempt();
        assert_eq!(
            confirm_wait(),
            super::super::reconnect::RECONNECT_BACKOFF,
            "the confirm wait is the first reconnect backoff"
        );
        let started = std::time::Instant::now();
        let still_current = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            wait_before_confirm(&session, token),
        )
        .await
        .expect("the confirm wait ends");
        assert!(still_current, "this generation is still current");
        let elapsed = started.elapsed();
        assert!(
            elapsed >= confirm_wait(),
            "the confirm open runs only after the wait, elapsed {elapsed:?}"
        );
    }

    /// Cancel during the confirm wait does not open again.
    #[tokio::test]
    async fn a_cancel_during_the_confirm_wait_does_not_open() {
        let session = Arc::new(Session::new());
        let (token, _wake) = session.begin_attempt();
        let waiting = Arc::clone(&session);
        let task = tokio::spawn(async move { wait_before_confirm(&waiting, token).await });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        session.cancel_attempt();
        let still_current = tokio::time::timeout(std::time::Duration::from_secs(2), task)
            .await
            .expect("cancel ends the confirm wait")
            .expect("task");
        assert!(!still_current, "a superseded generation does not open");
    }

    /// A registration blob `is_registered` accepts. The password and profile
    /// key are fixtures, not a linked device.
    const REJECTED_REGISTRATION: &str = r#"{
        "signal_servers": "Production",
        "device_name": "thinwire",
        "phone_number": {
            "code": { "value": 1, "source": "plus" },
            "national": { "value": 2025550100 },
            "extension": null,
            "carrier": null
        },
        "uuid": "11111111-1111-1111-1111-111111111111",
        "pni": "22222222-2222-2222-2222-222222222222",
        "password": "rejected-device",
        "device_id": 2,
        "registration_id": 7,
        "pni_registration_id": 8,
        "profile_key": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="
    }"#;

    const KEPT_CONTACT: &str = "\
INSERT INTO contacts (uuid, name, profile_key, expire_timer, inbox_position) \
VALUES (?, 'Ada', ?, 0, 0)";

    const KEPT_GROUP: &str = "\
INSERT INTO groups (\
master_key, title, avatar, members, pending_members, requesting_members) \
VALUES (?, 'Kept', '', ?, ?, ?)";

    /// The phone removed this device. The registration row is gone, so the
    /// next begin calls `link_new`. The stored message, contact, and group stay.
    #[tokio::test]
    async fn a_link_after_device_removal_starts_a_new_link() {
        let path = std::env::temp_dir().join(format!(
            "thinwire-signal-removed-{}.sqlite",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let url = path.to_str().expect("temp path").to_string();
        let mut store = open_signal_store(&url).await.expect("store");
        let pool = open_test_pool(&url).await;
        sqlx::query("INSERT INTO kv (key, value) VALUES ('registration', ?)")
            .bind(REJECTED_REGISTRATION.as_bytes())
            .execute(&pool)
            .await
            .expect("registration");
        for (key, value) in [
            ("identity_keypair_aci", &[1u8][..]),
            ("sender_certificate", &[2u8][..]),
            ("master_key", &[3u8][..]),
        ] {
            sqlx::query("INSERT INTO kv (key, value) VALUES (?, ?)")
                .bind(key)
                .bind(value)
                .execute(&pool)
                .await
                .expect("device keys");
        }
        sqlx::query(
            "INSERT INTO sessions (address, device_id, identity, record) VALUES (?, 1, 'aci', ?)",
        )
        .bind("removed")
        .bind([4u8].as_slice())
        .execute(&pool)
        .await
        .expect("session");
        let loaded = store
            .load_registration_data()
            .await
            .expect("registration decodes");
        assert!(loaded.is_some(), "the rejected device is still registered");
        assert_eq!(store_link(store.is_registered().await), StoreLink::Existing);

        let thread = Thread::Contact(ServiceId::Aci(Uuid::from_u128(7).into()));
        let content = envelope(
            Uuid::from_u128(7),
            DataMessage {
                body: Some("kept after removal".into()),
                ..Default::default()
            },
        );
        store.save_message(&thread, content).await.expect("history");
        sqlx::query(KEPT_CONTACT)
            .bind(Uuid::from_u128(9).as_bytes().as_slice())
            .bind([9u8; 32].as_slice())
            .execute(&pool)
            .await
            .expect("contact");
        let empty: &[u8] = &[];
        sqlx::query(KEPT_GROUP)
            .bind([8u8; 32].as_slice())
            .bind(empty)
            .bind(empty)
            .bind(empty)
            .execute(&pool)
            .await
            .expect("group");

        let removed_aci = Uuid::parse_str("11111111-1111-1111-1111-111111111111").expect("aci");
        assert!(
            forget_rejected_registration(&mut store, &url).await,
            "the rejected registration is cleared"
        );
        assert_eq!(
            read_prior_aci(&url).await.expect("prior aci row"),
            Some(removed_aci),
            "the wiped registration keeps its ACI for the next link"
        );
        assert!(
            forget_rejected_registration(&mut store, &url).await,
            "a second wipe still has the ACI to store"
        );
        assert_eq!(
            read_prior_aci(&url).await.expect("prior aci row"),
            Some(removed_aci),
            "a second wipe keeps the ACI"
        );

        assert!(
            !store.is_registered().await,
            "the next begin must not load the rejected registration"
        );
        assert_eq!(store_link(store.is_registered().await), StoreLink::New);
        let kept = store
            .message(&thread, 1_700_000_000_000)
            .await
            .expect("history read");
        assert!(kept.is_some(), "local chat history stays");
        let sessions: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sessions")
            .fetch_one(&pool)
            .await
            .expect("sessions");
        assert_eq!(sessions, 0, "the rejected session is gone");
        let keys: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM kv WHERE key IN (?, ?, ?, ?)")
            .bind("registration")
            .bind("identity_keypair_aci")
            .bind("sender_certificate")
            .bind("master_key")
            .fetch_one(&pool)
            .await
            .expect("keys");
        assert_eq!(keys, 0, "the rejected credentials are gone");
        let messages: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM thread_messages")
            .fetch_one(&pool)
            .await
            .expect("messages");
        assert_eq!(messages, 1);
        let contact: String = sqlx::query_scalar("SELECT name FROM contacts")
            .fetch_one(&pool)
            .await
            .expect("contact");
        assert_eq!(contact, "Ada", "the contact name stays");
        let group: String = sqlx::query_scalar("SELECT title FROM groups")
            .fetch_one(&pool)
            .await
            .expect("group");
        assert_eq!(group, "Kept", "the group name stays");

        pool.close().await;
        store.close().await.ok();
        let _ = std::fs::remove_file(&path);
    }

    /// A thread with no subscriber of its own can rebuild the callsite cache
    /// and store "never" for every line. This subscriber is the global one
    /// the bare thread asks. `sometimes` keeps that rebuild from storing
    /// "never", and each event then asks the subscriber on the thread that
    /// logs. `always` would skip that check and leave the line enabled on
    /// every thread.
    ///
    /// Keep this copy in sync with the other `keep_callsite_interest` copies.
    fn keep_callsite_interest() {
        struct Fallback;

        impl tracing::Subscriber for Fallback {
            fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
                true
            }

            fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
                tracing::span::Id::from_u64(1)
            }

            fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

            fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

            fn event(&self, _: &tracing::Event<'_>) {}

            fn enter(&self, _: &tracing::span::Id) {}

            fn exit(&self, _: &tracing::span::Id) {}

            fn register_callsite(
                &self,
                _: &'static tracing::Metadata<'static>,
            ) -> tracing::subscriber::Interest {
                tracing::subscriber::Interest::sometimes()
            }
        }

        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            // Intentional. The first caller wins, and a later call fails.
            let _ = tracing::subscriber::set_global_default(Fallback);
        });
    }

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
        keep_callsite_interest();
        let bytes = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let writer = Buf(std::sync::Arc::clone(&bytes));
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_max_level(tracing::Level::TRACE)
            .with_writer(move || writer.clone())
            .finish();
        (bytes, tracing::subscriber::set_default(subscriber))
    }

    fn logged(bytes: &std::sync::Mutex<Vec<u8>>) -> String {
        String::from_utf8_lossy(
            &bytes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
        .into_owned()
    }

    /// A delete that does not land leaves the rejected registration loadable.
    /// The error log is the hint. History stays. The account still ends.
    #[tokio::test(flavor = "current_thread")]
    async fn a_failed_clear_keeps_the_rejected_registration() {
        let path = std::env::temp_dir().join(format!(
            "thinwire-signal-clear-fail-{}-{}.sqlite",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        let _ = std::fs::remove_file(&path);
        let url = path.to_str().expect("temp path").to_string();
        let mut store = open_signal_store(&url).await.expect("store");
        let pool = open_test_pool(&url).await;
        sqlx::query("INSERT INTO kv (key, value) VALUES ('registration', ?)")
            .bind(REJECTED_REGISTRATION.as_bytes())
            .execute(&pool)
            .await
            .expect("registration");
        sqlx::query("INSERT INTO kv (key, value) VALUES ('identity_keypair_aci', ?)")
            .bind([1u8].as_slice())
            .execute(&pool)
            .await
            .expect("device key");
        let thread = Thread::Contact(ServiceId::Aci(Uuid::from_u128(7).into()));
        store
            .save_message(
                &thread,
                envelope(
                    Uuid::from_u128(7),
                    DataMessage {
                        body: Some("kept when the clear fails".into()),
                        ..Default::default()
                    },
                ),
            )
            .await
            .expect("history");
        sqlx::query(
            "CREATE TRIGGER thinwire_block_kv_delete BEFORE DELETE ON kv BEGIN SELECT RAISE(ABORT, 'clear blocked'); END",
        )
        .execute(&pool)
        .await
        .expect("block deletes");

        let (quiet, quiet_guard) = capture_logs();
        tracing::callsite::rebuild_interest_cache();
        note_if_rejected_registration_survived(true, true);
        note_if_rejected_registration_survived(false, false);
        note_if_rejected_registration_survived(true, false);
        assert!(
            !logged(&quiet).contains(REJECTED_REGISTRATION_STILL_LOADABLE),
            "a clear that worked, or a row that is already gone, is not this miss"
        );
        drop(quiet_guard);

        let (bytes, guard) = capture_logs();
        tracing::callsite::rebuild_interest_cache();
        let cleared = forget_rejected_registration(&mut store, &url).await;
        assert!(!cleared, "a blocked delete is a failed clear");
        let registered = store.is_registered().await;
        assert!(
            registered,
            "the rejected registration row is still loadable"
        );
        assert_eq!(store_link(registered), StoreLink::Existing);
        note_if_rejected_registration_survived(cleared, registered);
        let log = logged(&bytes);
        drop(guard);
        assert!(
            log.contains("ERROR"),
            "the failed clear is an error log: {log}"
        );
        assert!(
            !log.contains("WARN"),
            "the failed clear is not a warning: {log}"
        );
        assert!(
            log.contains(CLEAR_REGISTRATION_FAILED),
            "the registration delete is in the log: {log}"
        );
        assert!(
            log.contains(CLEAR_KEYS_FAILED),
            "the key delete is in the log: {log}"
        );
        assert!(
            log.contains(REJECTED_REGISTRATION_STILL_LOADABLE),
            "run_linked records that the next begin loads this row: {log}"
        );
        assert!(
            !log.contains("rejected-device") && !log.contains("2025550100"),
            "the log has no registration data: {log}"
        );
        let keys: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM kv WHERE key IN (?, ?)")
            .bind("registration")
            .bind("identity_keypair_aci")
            .fetch_one(&pool)
            .await
            .expect("keys");
        assert_eq!(
            keys, 2,
            "the rejected credentials stay when the delete fails"
        );
        let messages: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM thread_messages")
            .fetch_one(&pool)
            .await
            .expect("messages");
        assert_eq!(messages, 1, "a failed clear does not drop history");

        pool.close().await;
        store.close().await.ok();
        let _ = std::fs::remove_file(&path);
    }

    /// The same phone number links again after removal. The ACI is unchanged,
    /// so contacts, groups, messages, and profiles stay in this store.
    #[tokio::test]
    async fn a_same_aci_relink_keeps_one_history_row() {
        let dir = temp_session_dir("same-aci");
        let (mut store, url, pool) = open_session_db(&dir).await;
        insert_registration(&pool, REJECTED_REGISTRATION).await;
        let aci = registered_aci(&store).await;
        let thread = kept_thread();
        store
            .save_message(
                &thread,
                kept_envelope("kept after the same number linked again"),
            )
            .await
            .expect("history");
        store.save_contact(&kept_contact()).await.expect("contact");
        store
            .save_group([8u8; 32], kept_group())
            .await
            .expect("group");
        insert_kept_profile(&pool).await;
        assert!(
            forget_rejected_registration(&mut store, &url).await,
            "removal clears the registration row"
        );
        assert_eq!(
            read_prior_aci(&url).await.expect("prior aci row"),
            Some(aci),
            "the ACI stays after the key wipe"
        );
        pool.close().await;
        store.close().await.ok();

        let (pending, _pending_url, pending_pool) = open_pending_db(&dir).await;
        insert_registration(&pending_pool, REJECTED_REGISTRATION).await;
        pending_pool.close().await;
        pending.close().await.ok();

        separate_previous_account(&dir)
            .await
            .expect("the same ACI keeps the stored chats");
        assert!(
            !pending_store_path(&dir).exists(),
            "the pending link is placed in the session store"
        );
        assert!(
            !dir.join(RETAINED_DIR).exists(),
            "the same account keeps the session file"
        );
        let (tx, mut rx) = mpsc::unbounded_channel();
        assert!(
            !publish_retained_accounts(&dir, &tx).await,
            "the same number does not add a second account row"
        );
        drop(tx);
        let mut events = Vec::new();
        while let Some(event) = rx.recv().await {
            events.push(event);
        }
        assert!(
            events
                .iter()
                .all(|event| matches!(event, AdapterEvent::Status { .. })),
            "the same number publishes no chats: {events:?}"
        );
        assert!(
            events.iter().all(|event| !matches!(
                event,
                AdapterEvent::Status { detail, .. } if detail == SIGNAL_PREVIOUS_ACCOUNT
            )),
            "the same number is not a previous account: {events:?}"
        );

        let store = open_signal_store(&url).await.expect("store");
        assert_eq!(
            store
                .load_registration_data()
                .await
                .expect("registration")
                .expect("the same account is registered")
                .service_ids
                .aci,
            aci
        );
        assert_eq!(
            read_prior_aci(&url).await.expect("prior aci row"),
            None,
            "the compare consumes the saved ACI"
        );
        let kept = store
            .message(&thread, 1_700_000_000_000)
            .await
            .expect("history read")
            .expect("the message stays in the existing store");
        match kept.body {
            ContentBody::DataMessage(message) => {
                assert_eq!(
                    message.body.as_deref(),
                    Some("kept after the same number linked again")
                );
            }
            _ => panic!("stored history is a data message"),
        }
        let rows = account_rows(&sqlite_store_path(&dir)).await;
        assert_eq!(rows.messages, 1, "relink does not add a second history row");
        assert_eq!(rows.contacts, 1, "the contact stays on this account");
        assert_eq!(rows.groups, 1, "the group stays on this account");
        assert_eq!(rows.profiles, 1, "the profile stays on this account");
        assert_eq!(
            contact_names_of(&store).await,
            vec!["Ada".to_string()],
            "publish_chats still lists this contact"
        );
        assert_eq!(
            group_titles_of(&store).await,
            vec!["Kept".to_string()],
            "publish_chats still lists this group"
        );
        store.close().await.ok();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A different Signal account scans the QR after device removal.
    /// The new account's chat list is empty. The previous account's rows
    /// stay in the file that was moved aside.
    #[tokio::test(flavor = "current_thread")]
    async fn a_different_aci_link_keeps_the_previous_account_on_disk() {
        let dir = temp_session_dir("other-aci");
        let (mut store, url, pool) = open_session_db(&dir).await;
        insert_registration(&pool, REJECTED_REGISTRATION).await;
        let previous = registered_aci(&store).await;
        let thread = kept_thread();
        store
            .save_message(&thread, kept_envelope("previous account history"))
            .await
            .expect("history");
        store.save_contact(&kept_contact()).await.expect("contact");
        store
            .save_group([8u8; 32], kept_group())
            .await
            .expect("group");
        insert_kept_profile(&pool).await;
        assert!(
            forget_rejected_registration(&mut store, &url).await,
            "removal clears the registration row"
        );
        let before = account_rows(&sqlite_store_path(&dir)).await;
        assert_eq!(before.messages, 1);
        assert_eq!(before.contacts, 1);
        assert_eq!(before.groups, 1);
        assert_eq!(before.profiles, 1);
        pool.close().await;
        store.close().await.ok();

        let linked_aci = Uuid::from_u128(0x3333_3333_3333_3333_3333_3333_3333_3333);
        assert_ne!(linked_aci, previous);
        let (pending, _pending_url, pending_pool) = open_pending_db(&dir).await;
        insert_registration(&pending_pool, &registration_for(linked_aci)).await;
        pending_pool.close().await;
        pending.close().await.ok();

        let (bytes, guard) = capture_logs();
        tracing::callsite::rebuild_interest_cache();
        separate_previous_account(&dir)
            .await
            .expect("a different ACI moves the previous store aside");
        let log = logged(&bytes);
        drop(guard);
        assert!(
            !log.contains(&previous.to_string()) && !log.contains(&linked_aci.to_string()),
            "the log has no account id: {log}"
        );

        let aside = sqlite_store_path(&dir.join(RETAINED_DIR).join(previous.to_string()));
        assert!(aside.is_file(), "the previous store stays on disk");
        let kept_rows = account_rows(&aside).await;
        assert_eq!(
            kept_rows, before,
            "the previous rows stay in the moved store"
        );
        assert_eq!(
            registration_rows(&aside).await,
            0,
            "the new account credentials stay out of the previous store"
        );
        let aside_store = open_signal_store(aside.to_str().expect("path"))
            .await
            .expect("aside store");
        let old = aside_store
            .message(&thread, 1_700_000_000_000)
            .await
            .expect("history read")
            .expect("the previous history stays on disk");
        match old.body {
            ContentBody::DataMessage(message) => {
                assert_eq!(message.body.as_deref(), Some("previous account history"));
            }
            _ => panic!("stored history is a data message"),
        }
        assert_eq!(
            contact_names_of(&aside_store).await,
            vec!["Ada".to_string()]
        );
        assert_eq!(
            group_titles_of(&aside_store).await,
            vec!["Kept".to_string()]
        );
        aside_store.close().await.ok();

        let active = open_signal_store(&url).await.expect("active store");
        assert_eq!(
            active
                .load_registration_data()
                .await
                .expect("registration")
                .expect("the new account is registered")
                .service_ids
                .aci,
            linked_aci
        );
        assert!(
            contact_names_of(&active).await.is_empty(),
            "publish_chats has no previous contact"
        );
        assert!(
            group_titles_of(&active).await.is_empty(),
            "publish_chats has no previous group"
        );
        assert!(
            active
                .message(&thread, 1_700_000_000_000)
                .await
                .expect("history read")
                .is_none(),
            "publish_chats has no previous history"
        );
        let active_rows = account_rows(&sqlite_store_path(&dir)).await;
        assert_eq!(active_rows.messages, 0);
        assert_eq!(active_rows.contacts, 0);
        assert_eq!(active_rows.groups, 0);
        assert_eq!(active_rows.profiles, 0);

        active
            .save_message(&thread, kept_envelope("new account history"))
            .await
            .expect("new history");
        separate_previous_account(&dir)
            .await
            .expect("a second place has no pending link");
        let kept = active
            .message(&thread, 1_700_000_000_000)
            .await
            .expect("history read")
            .expect("the new account keeps its own history");
        match kept.body {
            ContentBody::DataMessage(message) => {
                assert_eq!(message.body.as_deref(), Some("new account history"));
            }
            _ => panic!("stored history is a data message"),
        }
        let still = account_rows(&aside).await;
        assert_eq!(still, before, "the previous store is left untouched");
        active.close().await.ok();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The previous ACI row cannot be written at device removal. The chats
    /// stay. The next link opens an empty store, and the old file stays on disk.
    #[tokio::test(flavor = "current_thread")]
    async fn a_missing_prior_aci_keeps_the_previous_account_on_disk() {
        let dir = temp_session_dir("unstored-aci");
        let (mut store, url, pool) = open_session_db(&dir).await;
        insert_registration(&pool, REJECTED_REGISTRATION).await;
        let aci = registered_aci(&store).await;
        let thread = kept_thread();
        store
            .save_message(
                &thread,
                kept_envelope("kept when the account id cannot be stored"),
            )
            .await
            .expect("history");
        store.save_contact(&kept_contact()).await.expect("contact");
        store
            .save_group([8u8; 32], kept_group())
            .await
            .expect("group");
        insert_kept_profile(&pool).await;
        sqlx::query(
            "CREATE TRIGGER thinwire_block_prior BEFORE INSERT ON kv \
                WHEN NEW.key = 'thinwire_prior_aci' \
                BEGIN SELECT RAISE(ABORT, 'blocked'); END",
        )
        .execute(&pool)
        .await
        .expect("block the account id row");

        let (bytes, guard) = capture_logs();
        tracing::callsite::rebuild_interest_cache();
        assert!(
            forget_rejected_registration(&mut store, &url).await,
            "the rejected registration is cleared"
        );
        let log = logged(&bytes);
        drop(guard);
        assert!(
            log.contains(PRIOR_ACI_NOT_STORED),
            "a missed account id row is an error log: {log}"
        );
        assert!(
            !log.contains(&aci.to_string()) && !log.contains("2025550100"),
            "the log has no account id and no phone number: {log}"
        );
        assert_eq!(
            read_prior_aci(&url).await.expect("prior aci row"),
            None,
            "the account id row was not stored"
        );
        let before = account_rows(&sqlite_store_path(&dir)).await;
        assert_eq!(before.messages, 1);
        assert_eq!(before.contacts, 1);
        assert_eq!(before.groups, 1);
        assert_eq!(before.profiles, 1);
        assert!(
            store
                .message(&thread, 1_700_000_000_000)
                .await
                .expect("history read")
                .is_some(),
            "a missed account id row leaves the history in place"
        );
        pool.close().await;
        store.close().await.ok();

        assert!(
            set_aside_store_without_aci(&dir)
                .await
                .expect("the next link moves the previous store aside")
        );
        let aside = sqlite_store_path(&dir.join(RETAINED_DIR).join("unstored"));
        assert!(aside.is_file(), "the previous store stays on disk");
        assert!(
            !dir.join(RETAINED_DIR).join(aci.to_string()).exists(),
            "a missed account id is not a directory name"
        );
        let kept_rows = account_rows(&aside).await;
        assert_eq!(
            kept_rows, before,
            "the previous rows stay in the moved store"
        );

        let fresh = open_signal_store(&url).await.expect("fresh store");
        assert!(
            contact_names_of(&fresh).await.is_empty(),
            "publish_chats has no previous contact"
        );
        assert!(
            group_titles_of(&fresh).await.is_empty(),
            "publish_chats has no previous group"
        );
        assert!(
            fresh
                .message(&thread, 1_700_000_000_000)
                .await
                .expect("history read")
                .is_none(),
            "publish_chats has no previous history"
        );
        let fresh_rows = account_rows(&sqlite_store_path(&dir)).await;
        assert_eq!(fresh_rows.messages, 0);
        assert_eq!(fresh_rows.contacts, 0);
        assert_eq!(fresh_rows.groups, 0);
        assert_eq!(fresh_rows.profiles, 0);
        fresh.close().await.ok();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A different number links again. The previous store is published as a
    /// read-only account. The new store does not hold that history.
    #[tokio::test(flavor = "current_thread")]
    async fn a_different_number_relink_publishes_the_old_account_read_only() {
        let dir = temp_session_dir("other-number-row");
        let (mut store, url, pool) = open_session_db(&dir).await;
        insert_registration(&pool, REJECTED_REGISTRATION).await;
        let previous = registered_aci(&store).await;
        let contact = kept_contact();
        let thread = Thread::Contact(ServiceId::Aci(contact.uuid.into()));
        store
            .save_message(
                &thread,
                envelope(
                    contact.uuid,
                    DataMessage {
                        body: Some("previous account history".into()),
                        ..Default::default()
                    },
                ),
            )
            .await
            .expect("history");
        store.save_contact(&contact).await.expect("contact");
        assert!(
            forget_rejected_registration(&mut store, &url).await,
            "removal clears the registration row"
        );
        pool.close().await;
        store.close().await.ok();

        let linked_aci = Uuid::from_u128(0x3333_3333_3333_3333_3333_3333_3333_3333);
        assert_ne!(linked_aci, previous);
        let (pending, _pending_url, pending_pool) = open_pending_db(&dir).await;
        insert_registration(&pending_pool, &registration_for(linked_aci)).await;
        pending_pool.close().await;
        pending.close().await.ok();
        separate_previous_account(&dir)
            .await
            .expect("a different number moves the previous store aside");

        let (bytes, guard) = capture_logs();
        tracing::callsite::rebuild_interest_cache();
        let (tx, mut rx) = mpsc::unbounded_channel();
        assert!(
            publish_retained_accounts(&dir, &tx).await,
            "the previous account is a row"
        );
        drop(tx);
        let log = logged(&bytes);
        drop(guard);
        assert!(
            !log.contains(&previous.to_string()) && !log.contains(&linked_aci.to_string()),
            "the log has no account id: {log}"
        );

        let mut events = Vec::new();
        while let Some(event) = rx.recv().await {
            events.push(event);
        }
        let chat_id = signal_retained_chat_id(1, &contact.uuid.to_string());
        let chat = events.iter().find_map(|event| match event {
            AdapterEvent::ConversationUpsert { conversation } if conversation.id == chat_id => {
                Some(conversation)
            }
            _ => None,
        });
        let chat = chat.expect("the previous chat is published");
        assert!(!chat.writable, "the old row cannot send");
        assert_eq!(chat.title, "Ada");
        let body = events.iter().find_map(|event| match event {
            AdapterEvent::MessageReceived { message } if message.conversation_id == chat_id => {
                Some(message.body.as_str())
            }
            _ => None,
        });
        assert_eq!(body, Some("previous account history"));
        assert!(
            events.iter().any(|event| matches!(
                event,
                AdapterEvent::Status { detail, .. } if detail == SIGNAL_PREVIOUS_ACCOUNT
            )),
            "the core is told to keep the previous row"
        );
        let debug = format!("{events:?}");
        assert!(
            !debug.contains(&previous.to_string()) && !debug.contains(&linked_aci.to_string()),
            "events do not carry an account id: {debug}"
        );

        let active = open_signal_store(&url).await.expect("active store");
        assert!(
            contact_names_of(&active).await.is_empty(),
            "the new account does not list the previous contact"
        );
        active.close().await.ok();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Two retained stores whose directory names sort opposite to link order.
    /// The slot file keeps the link order. A later publish does not renumber.
    #[tokio::test(flavor = "current_thread")]
    async fn retained_slots_follow_link_order_not_directory_name() {
        let dir = temp_session_dir("slot-order");
        let first_aci = Uuid::parse_str("ffffffff-ffff-ffff-ffff-ffffffffffff").expect("aci");
        let second_aci = Uuid::parse_str("00000000-0000-4000-8000-00000000000b").expect("aci");
        let third_aci = Uuid::parse_str("aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa").expect("aci");
        assert!(
            second_aci.to_string() < first_aci.to_string(),
            "the second directory name sorts first"
        );
        let first_contact = named_contact(1, "First");
        let second_contact = named_contact(2, "Second");

        let (mut store, url, pool) = open_session_db(&dir).await;
        insert_registration(&pool, &registration_for(first_aci)).await;
        save_contact_message(&mut store, &first_contact, "first number").await;
        assert!(forget_rejected_registration(&mut store, &url).await);
        pool.close().await;
        store.close().await.ok();

        let (pending, _pending_url, pending_pool) = open_pending_db(&dir).await;
        insert_registration(&pending_pool, &registration_for(second_aci)).await;
        pending_pool.close().await;
        pending.close().await.ok();
        separate_previous_account(&dir)
            .await
            .expect("the first number moves aside");

        let (mut store, url, pool) = open_session_db(&dir).await;
        save_contact_message(&mut store, &second_contact, "second number").await;
        assert!(forget_rejected_registration(&mut store, &url).await);
        pool.close().await;
        store.close().await.ok();

        let (pending, _pending_url, pending_pool) = open_pending_db(&dir).await;
        insert_registration(&pending_pool, &registration_for(third_aci)).await;
        pending_pool.close().await;
        pending.close().await.ok();
        separate_previous_account(&dir)
            .await
            .expect("the second number moves aside");

        let first_slot = std::fs::read_to_string(
            dir.join(RETAINED_DIR)
                .join(first_aci.to_string())
                .join(RETAINED_SLOT_FILE),
        )
        .expect("slot");
        let second_slot = std::fs::read_to_string(
            dir.join(RETAINED_DIR)
                .join(second_aci.to_string())
                .join(RETAINED_SLOT_FILE),
        )
        .expect("slot");
        assert_eq!(first_slot, "1\n", "the first link keeps slot 1");
        assert_eq!(second_slot, "2\n", "the second link keeps slot 2");
        assert!(
            !first_slot.contains(&first_aci.to_string())
                && !second_slot.contains(&second_aci.to_string()),
            "a slot file has no account id"
        );

        let (bytes, guard) = capture_logs();
        tracing::callsite::rebuild_interest_cache();
        let (tx, mut rx) = mpsc::unbounded_channel();
        assert!(publish_retained_accounts(&dir, &tx).await);
        drop(tx);
        let log = logged(&bytes);
        drop(guard);
        let events = collect_events(&mut rx).await;
        let first_id = signal_retained_chat_id(1, &first_contact.uuid.to_string());
        let second_id = signal_retained_chat_id(2, &second_contact.uuid.to_string());
        assert!(
            events.iter().any(|event| matches!(
                event,
                AdapterEvent::ConversationUpsert { conversation } if conversation.id == first_id
            )),
            "the first link stays on slot 1"
        );
        assert!(
            events.iter().any(|event| matches!(
                event,
                AdapterEvent::ConversationUpsert { conversation } if conversation.id == second_id
            )),
            "the second link stays on slot 2"
        );
        let swapped_first = signal_retained_chat_id(1, &second_contact.uuid.to_string());
        let swapped_second = signal_retained_chat_id(2, &first_contact.uuid.to_string());
        assert!(
            events.iter().all(|event| !matches!(
                event,
                AdapterEvent::ConversationUpsert { conversation }
                    if conversation.id == swapped_first || conversation.id == swapped_second
            )),
            "directory order does not renumber the slots"
        );
        let debug = format!("{events:?}{log}");
        assert!(
            !debug.contains(&first_aci.to_string())
                && !debug.contains(&second_aci.to_string())
                && !debug.contains(&third_aci.to_string()),
            "the log and the events have no account id"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A, then B, then A again. A's retained copy moves back into the live
    /// store. A is not also a previous-account row. B stays read-only.
    #[tokio::test(flavor = "current_thread")]
    async fn a_return_to_an_earlier_number_keeps_one_history() {
        let dir = temp_session_dir("return-number");
        let aci_a = Uuid::from_u128(0xaaaa_aaaa_aaaa_aaaa_aaaa_aaaa_aaaa_aaaa);
        let aci_b = Uuid::from_u128(0xbbbb_bbbb_bbbb_bbbb_bbbb_bbbb_bbbb_bbbb);
        let ada = kept_contact();
        let bea = named_contact(8, "Bea");

        let (mut store, url, pool) = open_session_db(&dir).await;
        insert_registration(&pool, &registration_for(aci_a)).await;
        save_contact_message(&mut store, &ada, "kept on A").await;
        assert!(forget_rejected_registration(&mut store, &url).await);
        pool.close().await;
        store.close().await.ok();

        let (mut pending, _pending_url, pending_pool) = open_pending_db(&dir).await;
        insert_registration(&pending_pool, &registration_for(aci_b)).await;
        save_contact_message(&mut pending, &bea, "on B").await;
        pending_pool.close().await;
        pending.close().await.ok();
        separate_previous_account(&dir).await.expect("B replaces A");

        let (mut store, url, pool) = open_session_db(&dir).await;
        assert!(forget_rejected_registration(&mut store, &url).await);
        pool.close().await;
        store.close().await.ok();

        let (pending, _pending_url, pending_pool) = open_pending_db(&dir).await;
        insert_registration(&pending_pool, &registration_for(aci_a)).await;
        pending_pool.close().await;
        pending.close().await.ok();
        separate_previous_account(&dir).await.expect("A returns");

        assert!(
            !dir.join(RETAINED_DIR).join(aci_a.to_string()).exists(),
            "A is not left under retained/"
        );
        assert!(
            dir.join(RETAINED_DIR)
                .join(aci_b.to_string())
                .join(RETAINED_SLOT_FILE)
                .is_file(),
            "B stays retained"
        );

        let active = open_signal_store(&url).await.expect("live store");
        assert_eq!(
            active
                .load_registration_data()
                .await
                .expect("registration")
                .expect("A is registered")
                .service_ids
                .aci,
            aci_a
        );
        let thread = Thread::Contact(ServiceId::Aci(ada.uuid.into()));
        let kept = active
            .message(&thread, 1_700_000_000_000)
            .await
            .expect("history read")
            .expect("A's history is in the live store");
        match kept.body {
            ContentBody::DataMessage(message) => {
                assert_eq!(message.body.as_deref(), Some("kept on A"));
            }
            _ => panic!("stored history is a data message"),
        }
        assert_eq!(contact_names_of(&active).await, vec!["Ada".to_string()]);
        active.close().await.ok();

        let (bytes, guard) = capture_logs();
        tracing::callsite::rebuild_interest_cache();
        let (tx, mut rx) = mpsc::unbounded_channel();
        assert!(publish_retained_accounts(&dir, &tx).await);
        drop(tx);
        let log = logged(&bytes);
        drop(guard);
        let events = collect_events(&mut rx).await;
        let bea_id = signal_retained_chat_id(2, &bea.uuid.to_string());
        let ada_retained = signal_retained_chat_id(1, &ada.uuid.to_string());
        assert!(
            events.iter().any(|event| matches!(
                event,
                AdapterEvent::ConversationUpsert { conversation } if conversation.id == bea_id
            )),
            "B stays a previous account on its original slot"
        );
        assert!(
            events.iter().all(|event| !matches!(
                event,
                AdapterEvent::ConversationUpsert { conversation } if conversation.id == ada_retained
                    || conversation.title == "Ada"
            )),
            "A is not also a previous-account row"
        );
        let debug = format!("{events:?}{log}");
        assert!(
            !debug.contains(&aci_a.to_string()) && !debug.contains(&aci_b.to_string()),
            "the log and the events have no account id"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A is linked, then retained while B links. B is parked and A's finished
    /// link is still the pending file: the crash window before restoration.
    /// Startup recovery puts A's retained history on the live row. B's store
    /// stays byte for byte. A second recovery leaves both stores in place.
    #[tokio::test(flavor = "current_thread")]
    async fn a_pending_relink_crash_restores_the_retained_history() {
        let crash = crash_while_returning_to_a("pending-relink-crash").await;
        let (bytes, guard) = capture_logs();
        tracing::callsite::rebuild_interest_cache();
        recover_pending_link(&crash.dir)
            .await
            .expect("startup recovery restores A");
        recover_pending_link(&crash.dir)
            .await
            .expect("a second startup leaves the restored stores");
        let log = logged(&bytes);
        drop(guard);
        assert!(
            !log.contains(&crash.aci_a.to_string()) && !log.contains(&crash.aci_b.to_string()),
            "the log has no account id: {log}"
        );
        assert_a_is_live_and_b_is_kept(&crash).await;
        let _ = std::fs::remove_dir_all(&crash.dir);
    }

    /// The retained store has moved back and the pending link is still there.
    /// That is a crash during restoration. Recovery merges the pending link
    /// and leaves B's store in place. A second call does this again.
    #[tokio::test(flavor = "current_thread")]
    async fn a_pending_relink_crash_resumes_after_the_store_moves_back() {
        let crash = crash_while_returning_to_a("pending-relink-resume").await;
        assert!(
            restore_retained_account(&crash.dir, crash.aci_a)
                .await
                .expect("A moves back"),
            "A's retained store is the session file"
        );
        assert!(
            pending_store_path(&crash.dir).exists(),
            "the pending link is still on disk"
        );
        assert!(
            sqlite_store_path(&crash.dir).is_file(),
            "A's history is already the session file"
        );
        recover_pending_link(&crash.dir)
            .await
            .expect("startup recovery finishes the merge");
        recover_pending_link(&crash.dir)
            .await
            .expect("a second startup leaves the merged stores");
        assert_a_is_live_and_b_is_kept(&crash).await;
        let _ = std::fs::remove_dir_all(&crash.dir);
    }

    struct ReturningCrash {
        dir: std::path::PathBuf,
        url: String,
        aci_a: Uuid,
        aci_b: Uuid,
        b_tree: Vec<(String, Vec<u8>)>,
    }

    /// A linked, A retained when B links, B parked, A's link left in the pending file.
    async fn crash_while_returning_to_a(label: &str) -> ReturningCrash {
        let dir = temp_session_dir(label);
        let aci_a = Uuid::from_u128(0xaaaa_aaaa_aaaa_aaaa_aaaa_aaaa_aaaa_aa01);
        let aci_b = Uuid::from_u128(0xbbbb_bbbb_bbbb_bbbb_bbbb_bbbb_bbbb_bb02);
        let ada = kept_contact();
        let bea = named_contact(8, "Bea");

        let (mut store, url, pool) = open_session_db(&dir).await;
        insert_registration(&pool, &registration_for(aci_a)).await;
        save_contact_message(&mut store, &ada, "kept on A").await;
        assert!(forget_rejected_registration(&mut store, &url).await);
        pool.close().await;
        store.close().await.ok();

        let (mut pending, _pending_url, pending_pool) = open_pending_db(&dir).await;
        insert_registration(&pending_pool, &registration_for(aci_b)).await;
        save_contact_message(&mut pending, &bea, "on B").await;
        pending_pool.close().await;
        pending.close().await.ok();
        separate_previous_account(&dir)
            .await
            .expect("B replaces A and A is retained");

        let (mut store, url, pool) = open_session_db(&dir).await;
        assert!(forget_rejected_registration(&mut store, &url).await);
        pool.close().await;
        store.close().await.ok();

        let (pending, _pending_url, pending_pool) = open_pending_db(&dir).await;
        insert_registration(&pending_pool, &registration_for(aci_a)).await;
        pending_pool.close().await;
        pending.close().await.ok();
        park_previous_store(&dir, Some(aci_b))
            .await
            .expect("B is parked");

        assert!(
            !sqlite_store_path(&dir).exists(),
            "the crash is before restoration"
        );
        assert!(
            pending_store_path(&dir).exists(),
            "A's finished link is the pending file"
        );
        assert!(
            sqlite_store_path(&dir.join(RETAINED_DIR).join(aci_a.to_string())).is_file(),
            "A's history is still in the retained store"
        );
        let b_dir = dir.join(RETAINED_DIR).join(aci_b.to_string());
        let b_tree = directory_bytes(&b_dir);
        assert!(
            b_tree.iter().any(|(name, _)| name == "session.sqlite"),
            "B's history is in the retained store"
        );
        let url = sqlite_store_path(&dir).to_str().expect("path").to_string();
        ReturningCrash {
            dir,
            url,
            aci_a,
            aci_b,
            b_tree,
        }
    }

    async fn assert_a_is_live_and_b_is_kept(crash: &ReturningCrash) {
        let b_dir = crash.dir.join(RETAINED_DIR).join(crash.aci_b.to_string());
        assert_eq!(
            directory_bytes(&b_dir),
            crash.b_tree,
            "B's retained store stays byte for byte"
        );
        assert!(
            !pending_store_path(&crash.dir).exists(),
            "the pending link is placed"
        );
        assert!(
            !sqlite_store_path(&crash.dir.join(RETAINED_DIR).join(crash.aci_a.to_string()))
                .exists(),
            "A is not left under retained/"
        );

        let store = open_signal_store(&crash.url).await.expect("live store");
        assert_eq!(
            store
                .load_registration_data()
                .await
                .expect("registration")
                .expect("A is registered")
                .service_ids
                .aci,
            crash.aci_a
        );
        let ada = kept_contact();
        let thread = Thread::Contact(ServiceId::Aci(ada.uuid.into()));
        let kept = store
            .message(&thread, 1_700_000_000_000)
            .await
            .expect("history read")
            .expect("A's retained history is in the live store");
        match kept.body {
            ContentBody::DataMessage(message) => {
                assert_eq!(message.body.as_deref(), Some("kept on A"));
            }
            _ => panic!("stored history is a data message"),
        }
        assert_eq!(contact_names_of(&store).await, vec!["Ada".to_string()]);
        store.close().await.ok();

        let live_rows = account_rows(&sqlite_store_path(&crash.dir)).await;
        let b_rows = account_rows(&sqlite_store_path(&b_dir)).await;
        assert_eq!(live_rows.messages, 1, "A's message stays one row");
        assert_eq!(live_rows.contacts, 1, "A's contact stays");
        assert_eq!(b_rows.messages, 1, "B's message stays");
        assert_eq!(b_rows.contacts, 1, "B's contact stays");

        let (bytes, guard) = capture_logs();
        tracing::callsite::rebuild_interest_cache();
        let (tx, mut rx) = mpsc::unbounded_channel();
        assert!(
            publish_retained_accounts(&crash.dir, &tx).await,
            "B is still a previous account"
        );
        drop(tx);
        let log = logged(&bytes);
        drop(guard);
        let events = collect_events(&mut rx).await;
        let bea = named_contact(8, "Bea");
        let bea_id = signal_retained_chat_id(2, &bea.uuid.to_string());
        let ada_retained = signal_retained_chat_id(1, &ada.uuid.to_string());
        assert!(
            events.iter().any(|event| matches!(
                event,
                AdapterEvent::MessageReceived { message }
                    if message.conversation_id == bea_id && message.body.as_str() == "on B"
            )),
            "B's history is still reachable"
        );
        assert!(
            events.iter().all(|event| !matches!(
                event,
                AdapterEvent::ConversationUpsert { conversation } if conversation.id == ada_retained
                    || conversation.title == "Ada"
            )),
            "A's history is the live row, so publish does not skip a stranded copy"
        );
        let debug = format!("{events:?}{log}");
        assert!(
            !debug.contains(&crash.aci_a.to_string()) && !debug.contains(&crash.aci_b.to_string()),
            "the log and the events have no account id"
        );
    }

    fn directory_bytes(dir: &std::path::Path) -> Vec<(String, Vec<u8>)> {
        let mut files = Vec::new();
        let mut pending = vec![dir.to_path_buf()];
        while let Some(current) = pending.pop() {
            let Ok(read) = std::fs::read_dir(&current) else {
                continue;
            };
            for entry in read.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    pending.push(path);
                    continue;
                }
                let name = path
                    .strip_prefix(dir)
                    .expect("prefix")
                    .to_string_lossy()
                    .into_owned();
                files.push((name, std::fs::read(&path).expect("bytes")));
            }
        }
        files.sort();
        files
    }

    /// Link A, then B, then C. Return to C, then link D.
    ///
    /// C is parked at the highest slot. The return drops that slot file.
    /// The store moved aside for D must take a new slot.
    #[tokio::test(flavor = "current_thread")]
    async fn a_returned_slot_is_not_reused_by_the_next_link() {
        let dir = temp_session_dir("slot-high-water");
        let aci_a = Uuid::from_u128(0xaaa1_0000_0000_0000_0000_0000_0000_0001);
        let aci_b = Uuid::from_u128(0xbbb2_0000_0000_0000_0000_0000_0000_0002);
        let aci_c = Uuid::from_u128(0xccc3_0000_0000_0000_0000_0000_0000_0003);
        let aci_d = Uuid::from_u128(0xddd4_0000_0000_0000_0000_0000_0000_0004);
        let ada = named_contact(1, "Ada");

        let (mut store, url, pool) = open_session_db(&dir).await;
        insert_registration(&pool, &registration_for(aci_a)).await;
        save_contact_message(&mut store, &ada, "on A").await;
        assert!(forget_rejected_registration(&mut store, &url).await);
        pool.close().await;
        store.close().await.ok();

        replace_with_account(&dir, aci_b).await;
        replace_with_account(&dir, aci_c).await;
        // Leave C, so C is the highest retained slot. Drop the live session
        // file, then return to C. That restore removes C's slot and does
        // not park another store first.
        replace_with_account(&dir, aci_a).await;
        let c_slot = std::fs::read_to_string(retained_slot_path(&dir, aci_c)).expect("C slot");
        assert_eq!(c_slot, "3\n", "C is the highest slot");
        remove_sqlite_files(&sqlite_store_path(&dir)).expect("drop the live session");
        replace_with_account(&dir, aci_c).await;
        assert!(
            !retained_slot_path(&dir, aci_c).exists(),
            "returning to C drops that slot file"
        );
        replace_with_account(&dir, aci_d).await;
        let parked =
            std::fs::read_to_string(retained_slot_path(&dir, aci_c)).expect("slot written for D");
        assert_ne!(parked, c_slot, "D must not reuse the slot C held");
        assert!(
            parked.trim().parse::<u32>().expect("slot") > 3,
            "D must get a new slot, got {parked:?}"
        );
        assert_eq!(
            std::fs::read_to_string(retained_slot_path(&dir, aci_b)).expect("B slot"),
            "2\n",
            "B keeps its slot"
        );
        let mark = std::fs::read_to_string(dir.join(RETAINED_DIR).join(RETAINED_NEXT_SLOT_FILE))
            .expect("high-water mark");
        let mark: u32 = mark.trim().parse().expect("mark");
        let parked: u32 = parked.trim().parse().expect("slot");
        assert!(
            mark > parked,
            "the high-water mark stays above the slot D's link wrote"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    async fn replace_with_account(dir: &std::path::Path, aci: Uuid) {
        let session = sqlite_store_path(dir);
        if session.is_file() {
            let url = session.to_str().expect("path").to_string();
            let mut store = open_signal_store(&url).await.expect("store");
            assert!(
                forget_rejected_registration(&mut store, &url).await,
                "the open account can be cleared"
            );
            store.close().await.ok();
        }
        let (pending, _pending_url, pending_pool) = open_pending_db(dir).await;
        insert_registration(&pending_pool, &registration_for(aci)).await;
        pending_pool.close().await;
        pending.close().await.ok();
        separate_previous_account(dir)
            .await
            .expect("the link is placed");
    }

    fn retained_slot_path(dir: &std::path::Path, aci: Uuid) -> std::path::PathBuf {
        dir.join(RETAINED_DIR)
            .join(aci.to_string())
            .join(RETAINED_SLOT_FILE)
    }

    fn no_temp_files(dir: &std::path::Path) -> bool {
        let mut pending = vec![dir.to_path_buf()];
        while let Some(current) = pending.pop() {
            let Ok(read) = std::fs::read_dir(&current) else {
                continue;
            };
            for entry in read.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    pending.push(path);
                    continue;
                }
                if path
                    .file_name()
                    .is_some_and(|name| name.to_string_lossy().ends_with(".tmp"))
                {
                    return false;
                }
            }
        }
        true
    }

    /// Publishing a previous account, and loading an older page, does not
    /// write a slot file. The link path does, including a file a crash skipped.
    #[tokio::test(flavor = "current_thread")]
    async fn a_retained_read_does_not_write_a_slot_file() {
        let dir = temp_session_dir("retained-read-slot");
        let aci = Uuid::from_u128(0xabc0_0000_0000_0000_0000_0000_0000_0001);
        let aside = dir.join(RETAINED_DIR).join(aci.to_string());
        std::fs::create_dir_all(&aside).expect("dir");
        let url = sqlite_store_path(&aside)
            .to_str()
            .expect("path")
            .to_string();
        let mut store = open_signal_store(&url).await.expect("store");
        let contact = named_contact(3, "Ada");
        save_contact_message(&mut store, &contact, "kept").await;
        store.close().await.ok();
        let slot_bytes = b"1\n".to_vec();
        std::fs::write(aside.join(RETAINED_SLOT_FILE), &slot_bytes).expect("slot");

        let gap = dir.join(RETAINED_DIR).join("gap");
        std::fs::create_dir_all(&gap).expect("dir");
        std::fs::write(sqlite_store_path(&gap), []).expect("store with no slot");

        let (tx, mut rx) = mpsc::unbounded_channel();
        assert!(publish_retained_accounts(&dir, &tx).await);
        drop(tx);
        let _ = collect_events(&mut rx).await;

        let chat_id = signal_retained_chat_id(1, &contact.uuid.to_string());
        let before_id = signal_message_id(1_700_000_000_000, &contact.uuid.to_string());
        let (tx, mut rx) = mpsc::unbounded_channel();
        load_retained_older_page(&dir, &tx, &chat_id, &before_id, None).await;
        drop(tx);
        let _ = collect_events(&mut rx).await;

        assert_eq!(
            std::fs::read(aside.join(RETAINED_SLOT_FILE)).expect("slot"),
            slot_bytes,
            "a read leaves the slot file as it was"
        );
        assert!(
            !gap.join(RETAINED_SLOT_FILE).exists(),
            "a read does not create a slot file"
        );
        assert!(
            !dir.join(RETAINED_DIR)
                .join(RETAINED_NEXT_SLOT_FILE)
                .exists(),
            "a read does not write the high-water mark"
        );

        repair_retained_slots(&dir).expect("the link path fills the gap");
        assert_eq!(
            std::fs::read_to_string(gap.join(RETAINED_SLOT_FILE)).expect("repaired slot"),
            "2\n",
            "the skipped slot is filled from the high-water mark"
        );
        assert_eq!(
            std::fs::read(aside.join(RETAINED_SLOT_FILE)).expect("slot"),
            slot_bytes,
            "the repair leaves an existing slot file"
        );
        assert!(
            no_temp_files(&dir),
            "a slot write renames the temp file into place"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A failed removal leaves `retained/<aci>/` in place, so the next park
    /// uses `retained/<aci>-2`. A return finds that store and removes both
    /// directories. The history stays on the live row.
    #[tokio::test(flavor = "current_thread")]
    async fn a_return_finds_a_suffixed_retained_directory() {
        let dir = temp_session_dir("aci-suffix");
        let aci_a = Uuid::from_u128(0xa11a_0000_0000_0000_0000_0000_0000_000a);
        let aci_b = Uuid::from_u128(0xb22b_0000_0000_0000_0000_0000_0000_000b);
        let ada = named_contact(4, "Ada");

        let (mut store, url, pool) = open_session_db(&dir).await;
        insert_registration(&pool, &registration_for(aci_a)).await;
        save_contact_message(&mut store, &ada, "kept on the suffixed store").await;
        assert!(forget_rejected_registration(&mut store, &url).await);
        pool.close().await;
        store.close().await.ok();

        let leftover = dir.join(RETAINED_DIR).join(aci_a.to_string());
        std::fs::create_dir_all(&leftover).expect("leftover dir");
        let suffixed = dir.join(RETAINED_DIR).join(format!("{aci_a}-2"));
        assert!(
            retained_dir_is_live(&suffixed, Some(aci_a)),
            "a suffixed directory is the same account"
        );
        assert!(
            !retained_dir_is_live(&suffixed, Some(aci_b)),
            "a suffixed directory is not another account"
        );

        replace_with_account(&dir, aci_b).await;
        assert!(
            sqlite_store_path(&suffixed).is_file(),
            "the next park uses the suffixed directory"
        );
        assert!(
            !sqlite_store_path(&leftover).is_file(),
            "the leftover directory has no store"
        );

        replace_with_account(&dir, aci_a).await;
        assert!(
            !suffixed.exists(),
            "the return removes the suffixed directory"
        );
        assert!(
            !leftover.exists(),
            "the return removes the leftover directory"
        );

        let active = open_signal_store(&url).await.expect("live store");
        assert_eq!(registered_aci(&active).await, aci_a);
        let thread = Thread::Contact(ServiceId::Aci(ada.uuid.into()));
        let kept = active
            .message(&thread, 1_700_000_000_000)
            .await
            .expect("history read")
            .expect("the suffixed store is the live history");
        match kept.body {
            ContentBody::DataMessage(message) => {
                assert_eq!(message.body.as_deref(), Some("kept on the suffixed store"));
            }
            _ => panic!("stored history is a data message"),
        }
        active.close().await.ok();

        let (bytes, guard) = capture_logs();
        tracing::callsite::rebuild_interest_cache();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let _ = publish_retained_accounts(&dir, &tx).await;
        drop(tx);
        let log = logged(&bytes);
        drop(guard);
        let events = collect_events(&mut rx).await;
        assert!(
            events.iter().all(|event| !matches!(
                event,
                AdapterEvent::ConversationUpsert { conversation }
                    if conversation.title == "Ada"
            )),
            "the returned number is not also a previous account"
        );
        let debug = format!("{events:?}{log}");
        assert!(
            !debug.contains(&aci_a.to_string()) && !debug.contains(&aci_b.to_string()),
            "the log and the events have no account id"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A retained chat with more than one page loads the older page.
    /// The messages stay in order. The store is not sent to.
    #[tokio::test(flavor = "current_thread")]
    async fn a_retained_chat_pages_past_the_first_page() {
        let dir = temp_session_dir("retained-pages");
        let aci = Uuid::parse_str("cccccccc-cccc-cccc-cccc-cccccccccccc").expect("aci");
        let contact = named_contact(42, "Ada");
        let aside = dir.join(RETAINED_DIR).join(aci.to_string());
        std::fs::create_dir_all(&aside).expect("dir");
        let url = sqlite_store_path(&aside)
            .to_str()
            .expect("path")
            .to_string();
        let mut store = open_signal_store(&url).await.expect("store");
        let count = HISTORY_PAGE + 10;
        let thread = Thread::Contact(ServiceId::Aci(contact.uuid.into()));
        store.save_contact(&contact).await.expect("contact");
        for n in 1..=count {
            let body = format!("m-{n:02}");
            store
                .save_message(
                    &thread,
                    envelope_at(
                        contact.uuid,
                        &body,
                        1_700_000_000_000 + i64::try_from(n).expect("n"),
                    ),
                )
                .await
                .expect("history");
        }
        store.close().await.ok();
        std::fs::write(aside.join(RETAINED_SLOT_FILE), "1\n").expect("slot");

        let (tx, mut rx) = mpsc::unbounded_channel();
        assert!(publish_retained_accounts(&dir, &tx).await);
        drop(tx);
        let events = collect_events(&mut rx).await;
        let chat_id = signal_retained_chat_id(1, &contact.uuid.to_string());
        let first: Vec<&str> = events
            .iter()
            .filter_map(|event| match event {
                AdapterEvent::MessageReceived { message } if message.conversation_id == chat_id => {
                    Some(message.body.as_str())
                }
                _ => None,
            })
            .collect();
        assert_eq!(first.len(), HISTORY_PAGE, "the first publish is one page");
        assert_eq!(first.first().copied(), Some("m-11"));
        assert_eq!(first.last().copied(), Some("m-60"));
        let oldest = events
            .iter()
            .find_map(|event| match event {
                AdapterEvent::MessageReceived { message }
                    if message.conversation_id == chat_id && message.body == "m-11" =>
                {
                    Some(message.id.clone())
                }
                _ => None,
            })
            .expect("oldest id of the first page");

        let (tx, mut rx) = mpsc::unbounded_channel();
        load_retained_older_page(&dir, &tx, &chat_id, &oldest, None).await;
        drop(tx);
        let events = collect_events(&mut rx).await;
        let second: Vec<String> = events
            .iter()
            .filter_map(|event| match event {
                AdapterEvent::MessageReceived { message } if message.conversation_id == chat_id => {
                    Some(message.body.clone())
                }
                _ => None,
            })
            .collect();
        let older: Vec<String> = (1..=10).map(|n| format!("m-{n:02}")).collect();
        assert_eq!(second, older, "the older page is the rest, oldest first");
        assert!(
            events.iter().any(|event| matches!(
                event,
                AdapterEvent::OlderHistoryLoaded {
                    more: false,
                    note: None,
                    ..
                }
            )),
            "the older page reaches the start of the chat"
        );
        assert!(
            events.iter().all(|event| !matches!(
                event,
                AdapterEvent::SendRejected { .. } | AdapterEvent::SendAccepted { .. }
            )),
            "paging does not send"
        );
        let debug = format!("{events:?}");
        assert!(
            !debug.contains(&aci.to_string()),
            "events have no account id: {debug}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_retained_chat_loads_every_page_until_the_store_ends() {
        let dir = temp_session_dir("retained-every-page");
        let aci = Uuid::parse_str("dddddddd-dddd-4ddd-8ddd-dddddddddddd").expect("aci");
        let contact = named_contact(42, "Ada");
        let aside = dir.join(RETAINED_DIR).join(aci.to_string());
        std::fs::create_dir_all(&aside).expect("dir");
        let path = sqlite_store_path(&aside);
        let url = path.to_str().expect("path").to_string();
        let mut store = open_signal_store(&url).await.expect("store");
        let count = HISTORY_PAGE * 3;
        assert_eq!(count, 150, "three pages of readable rows");
        let thread = Thread::Contact(ServiceId::Aci(contact.uuid.into()));
        store.save_contact(&contact).await.expect("contact");
        let mut expected = Vec::with_capacity(count);
        for n in 1..=count {
            let body = format!("m-{n:03}");
            expected.push(body.clone());
            store
                .save_message(
                    &thread,
                    envelope_at(
                        contact.uuid,
                        &body,
                        1_700_000_000_000 + i64::try_from(n).expect("n"),
                    ),
                )
                .await
                .expect("history");
        }
        store.close().await.ok();
        let slot_path = aside.join(RETAINED_SLOT_FILE);
        std::fs::write(&slot_path, "1\n").expect("slot");
        let slot_bytes = std::fs::read(&slot_path).expect("slot");
        let kept = retained_kept_rows(&path).await;

        let (tx, mut rx) = mpsc::unbounded_channel();
        assert!(publish_retained_accounts(&dir, &tx).await);
        drop(tx);
        let events = collect_events(&mut rx).await;
        assert!(
            events.iter().all(|event| !matches!(
                event,
                AdapterEvent::SendRejected { .. } | AdapterEvent::SendAccepted { .. }
            )),
            "publish does not send"
        );
        let chat_id = signal_retained_chat_id(1, &contact.uuid.to_string());
        let mut snapshot = thinwire_core::state::Snapshot::new();
        snapshot.apply(AdapterEvent::Account {
            protocol: ProtocolId::Signal,
            state: AccountState::Linked,
        });
        for event in events {
            snapshot.apply(event);
        }
        snapshot.select_retained_signal(1);
        snapshot.pane.protocol = ProtocolId::Signal;
        snapshot.pane.conversation = Some(chat_id.clone());
        snapshot.pane.compose = "hello".into();
        assert!(!snapshot.can_send(), "a retained chat cannot send");
        assert_eq!(
            snapshot.selected_messages().len(),
            HISTORY_PAGE,
            "the first publish is one page"
        );
        assert_eq!(
            snapshot
                .selected_messages()
                .first()
                .map(|message| message.body.as_str()),
            Some(expected[count - HISTORY_PAGE].as_str()),
            "the open page starts at its oldest row"
        );

        let mut asked = Vec::new();
        let mut more_flags = Vec::new();
        for _ in 0..4 {
            if snapshot.older_state() == thinwire_core::state::OlderState::StartOfChat {
                break;
            }
            let before = snapshot
                .selected_messages()
                .first()
                .map(|message| message.id.clone())
                .expect("the open chat has a row");
            assert!(!asked.contains(&before), "an older page repeated {before}");
            asked.push(before.clone());
            let (tx, mut rx) = mpsc::unbounded_channel();
            load_retained_older_page(&dir, &tx, &chat_id, &before, None).await;
            drop(tx);
            let page = collect_events(&mut rx).await;
            let mut saw_loaded = false;
            for event in &page {
                match event {
                    AdapterEvent::OlderHistoryLoaded {
                        before_message_id,
                        more,
                        store_cursor,
                        note,
                        ..
                    } => {
                        assert_eq!(before_message_id, &before);
                        assert!(
                            store_cursor.is_none(),
                            "a readable page has no store cursor"
                        );
                        assert!(note.is_none(), "a readable page loaded");
                        more_flags.push(*more);
                        saw_loaded = true;
                    }
                    AdapterEvent::SendAccepted { .. } | AdapterEvent::SendRejected { .. } => {
                        panic!("paging sent: {event:?}");
                    }
                    _ => {}
                }
            }
            assert!(saw_loaded, "the page ended: {page:?}");
            for event in page {
                snapshot.apply(event);
            }
        }
        assert_eq!(
            snapshot.older_state(),
            thinwire_core::state::OlderState::StartOfChat,
            "asked {asked:?}, more {more_flags:?}"
        );
        assert!(
            matches!(more_flags.last(), Some(false))
                && more_flags.iter().rev().skip(1).all(|more| *more),
            "more is false only on the last page: {more_flags:?}"
        );
        let shown: Vec<String> = snapshot
            .selected_messages()
            .iter()
            .map(|message| message.body.clone())
            .collect();
        assert_eq!(shown, expected);
        assert!(!snapshot.can_send(), "a retained chat cannot send");
        let commands = snapshot.take_commands();
        assert!(
            commands.iter().all(|command| !matches!(
                command,
                thinwire_protocol::AdapterCommand::SendText { .. }
                    | thinwire_protocol::AdapterCommand::SendMedia { .. }
                    | thinwire_protocol::AdapterCommand::SendTopicText { .. }
                    | thinwire_protocol::AdapterCommand::ResendMessage { .. }
            )),
            "paging does not send: {commands:?}"
        );
        assert_eq!(
            retained_kept_rows(&path).await,
            kept,
            "paging keeps the stored rows"
        );
        assert_eq!(std::fs::read(&slot_path).expect("slot"), slot_bytes);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A retained directory with no `session.sqlite` is not an account.
    /// The publish does not create the file, and it does not emit a row.
    #[tokio::test(flavor = "current_thread")]
    async fn a_missing_retained_store_makes_no_row_and_no_file() {
        let dir = temp_session_dir("retained-missing");
        let account = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
        let aside = dir.join(RETAINED_DIR).join(account);
        std::fs::create_dir_all(&aside).expect("dir");
        let store_path = sqlite_store_path(&aside);

        let (bytes, guard) = capture_logs();
        tracing::callsite::rebuild_interest_cache();
        let (tx, mut rx) = mpsc::unbounded_channel();
        assert!(
            !publish_retained_accounts(&dir, &tx).await,
            "a missing store publishes no account"
        );
        drop(tx);
        let log = logged(&bytes);
        drop(guard);
        let events = collect_events(&mut rx).await;

        assert!(
            events.iter().all(|event| !matches!(
                event,
                AdapterEvent::ConversationUpsert { .. } | AdapterEvent::MessageReceived { .. }
            )),
            "a missing store adds no row: {events:?}"
        );
        assert!(
            !store_path.exists()
                && !sqlite_sidecar(&store_path, "-wal").exists()
                && !sqlite_sidecar(&store_path, "-shm").exists(),
            "a missing store creates no file"
        );
        assert!(
            std::fs::read_dir(&aside).expect("dir").next().is_none(),
            "the directory stays empty"
        );
        let lines: Vec<_> = log
            .lines()
            .filter(|line| line.contains(RETAINED_HISTORY_NOT_READ))
            .collect();
        assert_eq!(lines.len(), 1, "one log line: {log}");
        assert!(!log.contains(account), "the log has no account id: {log}");
        let url = store_path.to_str().expect("path");
        assert!(
            open_retained_store(url).await.is_err(),
            "the open fails when the file is missing"
        );
        assert!(!store_path.exists(), "the failed open creates no file");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A store file that cannot be opened keeps its slot.
    /// The file stays on disk. The publish tells the core to keep the row.
    #[tokio::test(flavor = "current_thread")]
    async fn a_unreadable_retained_store_keeps_its_slot() {
        let dir = temp_session_dir("retained-unreadable");
        let account = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
        let aside = dir.join(RETAINED_DIR).join(account);
        std::fs::create_dir_all(&aside).expect("dir");
        let store_path = sqlite_store_path(&aside);
        std::fs::write(&store_path, b"not a sqlite database").expect("file");
        std::fs::write(aside.join(RETAINED_SLOT_FILE), "4\n").expect("slot");

        let (bytes, guard) = capture_logs();
        tracing::callsite::rebuild_interest_cache();
        let (tx, mut rx) = mpsc::unbounded_channel();
        assert!(
            !publish_retained_stores(&dir, &tx, false).await,
            "a failed read publishes no chats"
        );
        drop(tx);
        let log = logged(&bytes);
        drop(guard);
        let events = collect_events(&mut rx).await;

        assert!(store_path.is_file(), "a failed read leaves the store file");
        assert_eq!(
            std::fs::read(&store_path).expect("file"),
            b"not a sqlite database",
            "a failed read does not replace the file"
        );
        assert!(
            events.iter().any(|event| matches!(
                event,
                AdapterEvent::Status { detail, .. }
                    if detail == &signal_retained_unreadable_detail(4)
            )),
            "the core is told to keep slot 4: {events:?}"
        );
        assert!(
            !thinwire_protocol::SIGNAL_RETAINED_UNREADABLE
                .chars()
                .any(|ch| ch.is_ascii_digit()),
            "the user-facing text has no slot count"
        );
        assert!(
            events.iter().all(|event| !matches!(
                event,
                AdapterEvent::ConversationUpsert { .. } | AdapterEvent::MessageReceived { .. }
            )),
            "a failed read adds no chat: {events:?}"
        );
        assert!(
            events.iter().any(|event| matches!(
                event,
                AdapterEvent::Status { detail, .. } if detail == SIGNAL_RETAINED_RESET
            )) && events.iter().any(|event| matches!(
                event,
                AdapterEvent::Status { detail, .. } if detail == SIGNAL_RETAINED_SETTLED
            )),
            "the publish still brackets the stores: {events:?}"
        );
        assert!(
            log.contains(RETAINED_HISTORY_NOT_READ)
                && log.contains("slot=4")
                && !log.contains(account),
            "the log keeps the slot count and names no account id: {log}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Reading a previous account does not change its rows.
    /// The store starts on the schema of the migrations through
    /// `base_keys_seen`. The open applies the later presage migrations.
    /// Row counts and message bodies stay. File bytes are not compared.
    /// `-wal` and `-shm` may appear.
    #[tokio::test(flavor = "current_thread")]
    async fn a_retained_read_does_not_change_stored_rows() {
        let dir = temp_session_dir("retained-read");
        let aside = dir.join(RETAINED_DIR).join("unstored");
        std::fs::create_dir_all(&aside).expect("dir");
        let contact = kept_contact();
        let message = one_stored_message(&contact).await;
        let path = sqlite_store_path(&aside);
        write_early_retained_store(&path, &contact, &message).await;
        std::fs::write(aside.join(RETAINED_SLOT_FILE), "1\n").expect("slot");

        let before = retained_kept_rows(&path).await;
        assert!(
            !column_exists(&path, "server_ts").await && column_exists(&path, "device_id").await,
            "the store still has the earlier schema"
        );
        assert!(before.count("contacts") >= 1 && before.count("thread_messages") >= 1);
        assert!(!before.messages.is_empty(), "the message body is stored");
        assert!(before.count("identities") >= 1 && before.key_rows >= 1);

        let url = path.to_str().expect("path");
        let opened = open_retained_store(url).await.expect("open migrates");
        opened.close().await.ok();
        let after_open = retained_kept_rows(&path).await;
        assert_eq!(after_open, before, "the migration keeps the rows");
        assert!(
            column_exists(&path, "server_ts").await && !column_exists(&path, "device_id").await,
            "the open applied the later migrations"
        );

        let (tx, mut rx) = mpsc::unbounded_channel();
        assert!(publish_retained_accounts(&dir, &tx).await);
        drop(tx);
        let _published = collect_events(&mut rx).await;
        let after_publish = retained_kept_rows(&path).await;
        assert_eq!(after_publish, before, "publish keeps the rows");

        let chat_id = signal_retained_chat_id(1, &contact.uuid.to_string());
        let before_id = signal_message_id(
            u64::try_from(message.ts).expect("ts"),
            &contact.uuid.to_string(),
        );
        let (tx, mut rx) = mpsc::unbounded_channel();
        load_retained_older_page(&dir, &tx, &chat_id, &before_id, None).await;
        drop(tx);
        let _paged = collect_events(&mut rx).await;
        let after_page = retained_kept_rows(&path).await;
        assert_eq!(after_page, before, "the older page keeps the rows");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A store moved into `retained/` is encrypted with the session key.
    /// A plain SQLite open cannot read it. The same key opens it again.
    #[tokio::test(flavor = "current_thread")]
    async fn a_retained_store_is_written_encrypted_and_reopens_with_the_key() {
        let dir = temp_session_dir("retained-encrypted");
        let aci = Uuid::from_u128(0x0a11_0000_0000_0000_0000_0000_0000_0001);
        let contact = named_contact(11, "Ada");
        let (mut store, _url, pool) = open_session_db(&dir).await;
        save_contact_message(&mut store, &contact, "kept encrypted").await;
        pool.close().await;
        store.close().await.ok();
        park_previous_store(&dir, Some(aci)).await.expect("park");
        let retained = sqlite_store_path(&dir.join(RETAINED_DIR).join(aci.to_string()));
        assert!(retained.is_file(), "the retained store is the moved file");
        assert!(
            !thinwire_protocol::is_plaintext_sqlite(&retained),
            "the retained store is not a plain SQLite file"
        );
        let plain = rusqlite::Connection::open(&retained);
        let readable = plain.is_ok_and(|connection| {
            connection
                .query_row("SELECT COUNT(*) FROM contacts", [], |row| {
                    row.get::<_, i64>(0)
                })
                .is_ok()
        });
        assert!(!readable, "a plain open cannot read the retained rows");
        let retained_url = retained.to_str().expect("path");
        let opened = open_retained_store(retained_url)
            .await
            .expect("the session key opens the retained store");
        let names = retained_contact_names(&opened).await;
        opened.close().await.ok();
        assert_eq!(
            names.get(&contact.uuid.to_string()).map(String::as_str),
            Some("Ada")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
    /// A publish with no live session does not tell the user to link first.
    /// The status lines name no phone number.
    #[tokio::test(flavor = "current_thread")]
    async fn a_startup_publish_does_not_wait_for_a_link() {
        let dir = temp_session_dir("startup-history");
        std::fs::create_dir_all(dir.join(RETAINED_DIR)).expect("dir");
        let (tx, mut rx) = mpsc::unbounded_channel();
        assert!(!publish_retained_stores(&dir, &tx, false).await);
        drop(tx);
        let events = collect_events(&mut rx).await;
        assert!(
            events.iter().all(|event| match event {
                AdapterEvent::Status {
                    protocol,
                    status,
                    detail,
                } => {
                    *protocol == ProtocolId::Signal
                        && *status == AdapterStatus::Ready
                        && (detail == SIGNAL_RETAINED_RESET || detail == SIGNAL_RETAINED_SETTLED)
                        && !detail.contains("shows again after you link")
                }
                _ => false,
            }),
            "a publish with no link sends only the retained brackets: {events:?}"
        );
        assert!(
            events.iter().any(|event| matches!(
                event,
                AdapterEvent::Status { detail, .. } if detail == SIGNAL_RETAINED_RESET
            )) && events.iter().any(|event| matches!(
                event,
                AdapterEvent::Status { detail, .. } if detail == SIGNAL_RETAINED_SETTLED
            )),
            "the publish still brackets the stores: {events:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn temp_session_dir(label: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "thinwire-signal-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("dir");
        dir
    }

    async fn open_session_db(dir: &std::path::Path) -> (SqliteStore, String, sqlx::SqlitePool) {
        let url = sqlite_store_path(dir).to_str().expect("path").to_string();
        let store = open_signal_store(&url).await.expect("store");
        let pool = open_test_pool(&url).await;
        (store, url, pool)
    }

    async fn open_pending_db(dir: &std::path::Path) -> (SqliteStore, String, sqlx::SqlitePool) {
        let url = pending_store_path(dir).to_str().expect("path").to_string();
        let store = open_signal_store(&url).await.expect("pending");
        let pool = open_test_pool(&url).await;
        (store, url, pool)
    }

    async fn open_test_pool(url: &str) -> sqlx::SqlitePool {
        let options = super::super::cipher::connect_options(url, false, false).expect("key");
        sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .expect("pool")
    }

    async fn insert_registration(pool: &sqlx::SqlitePool, registration: &str) {
        sqlx::query("INSERT INTO kv (key, value) VALUES ('registration', ?)")
            .bind(registration.as_bytes())
            .execute(pool)
            .await
            .expect("registration");
    }

    async fn registered_aci(store: &SqliteStore) -> Uuid {
        store
            .load_registration_data()
            .await
            .expect("registration decodes")
            .expect("registered")
            .service_ids
            .aci
    }

    fn kept_thread() -> Thread {
        Thread::Contact(ServiceId::Aci(Uuid::from_u128(7).into()))
    }

    fn kept_envelope(body: &str) -> Content {
        envelope(
            Uuid::from_u128(7),
            DataMessage {
                body: Some(body.into()),
                ..Default::default()
            },
        )
    }

    async fn insert_kept_profile(pool: &sqlx::SqlitePool) {
        let profile_uuid = Uuid::from_u128(9);
        sqlx::query("INSERT INTO profile_keys (uuid, key) VALUES (?, ?)")
            .bind(profile_uuid.as_bytes().as_slice())
            .bind([9u8; 32].as_slice())
            .execute(pool)
            .await
            .expect("profile key");
        sqlx::query(
            "INSERT INTO profiles (uuid, given_name, unrestricted_unidentified_access) VALUES (?, 'Ada', 0)",
        )
        .bind(profile_uuid.as_bytes().as_slice())
        .execute(pool)
        .await
        .expect("profile");
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct AccountRows {
        contacts: i64,
        groups: i64,
        messages: i64,
        profiles: i64,
    }

    #[derive(Debug, PartialEq, Eq)]
    struct KeptRows {
        counts: Vec<(&'static str, i64)>,
        messages: Vec<Vec<u8>>,
        key_rows: i64,
    }

    impl KeptRows {
        fn count(&self, table: &str) -> i64 {
            self.counts
                .iter()
                .find(|(name, _)| *name == table)
                .map(|(_, count)| *count)
                .unwrap_or(0)
        }
    }

    struct StoredMessage {
        content: Vec<u8>,
        sender: String,
        destination: String,
        recipient: Vec<u8>,
        ts: i64,
    }

    /// The migrations this open still applies sit after `base_keys_seen`.
    /// These checksums are SHA-384 of those earlier migration files, which
    /// is what sqlx records. The open then runs the rest.
    const EARLY_MIGRATIONS: &[(i64, &str)] = &[
        (
            20_250_112_201_436,
            "9fb066d52b0955ceda6045b86590b3f66f2f7340d9704ae1800c282639dd784e552e7ba205229edee641ac50900e8064",
        ),
        (
            20_250_731_181_329,
            "c7bad93659890c9ba89bf9cdedbda5bde6a38c6d14a707f7e0155e5bcbd98446f1818e594da1e71eee5b6f49bc25bd94",
        ),
        (
            20_251_019_115_300,
            "d847ccfa4cbf5455a10cd3929421a6c015e92df8b518ea150bffb7f6457c412d6142ab1384c6b7bc200ed9331ffe7638",
        ),
    ];

    const EARLY_SCHEMA: &[&str] = &[
        "CREATE TABLE kv (key TEXT PRIMARY KEY, value BLOB NOT NULL)",
        "CREATE TABLE sessions (
            address TEXT NOT NULL,
            device_id INTEGER NOT NULL,
            identity TEXT NOT NULL CHECK (identity IN ('aci', 'pni')),
            record BLOB NOT NULL,
            PRIMARY KEY (address, device_id, identity)
        )",
        "CREATE TABLE identities (
            address TEXT NOT NULL,
            device_id INTEGER NOT NULL,
            identity TEXT NOT NULL CHECK (identity IN ('aci', 'pni')),
            record BLOB NOT NULL,
            PRIMARY KEY (address, device_id, identity)
        )",
        "CREATE TABLE pre_keys (
            id INTEGER NOT NULL,
            identity TEXT NOT NULL CHECK (identity IN ('aci', 'pni')),
            record BLOB NOT NULL,
            PRIMARY KEY (id, identity)
        )",
        "CREATE TABLE signed_pre_keys (
            id INTEGER NOT NULL,
            identity TEXT NOT NULL CHECK (identity IN ('aci', 'pni')),
            record BLOB NOT NULL,
            PRIMARY KEY (id, identity)
        )",
        "CREATE TABLE kyber_pre_keys (
            id INTEGER NOT NULL,
            identity TEXT NOT NULL CHECK (identity IN ('aci', 'pni')),
            record BLOB NOT NULL,
            is_last_resort INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (id, identity)
        )",
        "CREATE TABLE sender_keys (
            address TEXT NOT NULL,
            device_id INTEGER NOT NULL,
            identity TEXT NOT NULL CHECK (identity IN ('aci', 'pni')),
            distribution_id TEXT NOT NULL,
            record BLOB NOT NULL,
            PRIMARY KEY (address, device_id, identity, distribution_id)
        )",
        "CREATE TABLE contacts (
            uuid BLOB NOT NULL PRIMARY KEY,
            phone_number TEXT,
            name TEXT NOT NULL,
            profile_key BLOB NOT NULL,
            expire_timer INTEGER NOT NULL,
            expire_timer_version INTEGER NOT NULL DEFAULT 2,
            inbox_position INTEGER NOT NULL,
            avatar BLOB
        )",
        "CREATE TABLE contacts_verification_state (
            destination_aci BLOB NOT NULL PRIMARY KEY,
            identity_key BLOB NOT NULL,
            is_verified BOOLEAN,
            FOREIGN KEY (destination_aci) REFERENCES contacts (uuid) ON UPDATE CASCADE
        )",
        "CREATE TABLE groups (
            master_key BLOB NOT NULL PRIMARY KEY,
            title TEXT NOT NULL,
            revision INTEGER NOT NULL DEFAULT 0,
            invite_link_password BLOB,
            access_control BLOB,
            avatar TEXT NOT NULL,
            description TEXT,
            members BLOB NOT NULL,
            pending_members BLOB NOT NULL,
            requesting_members BLOB NOT NULL
        )",
        "CREATE TABLE profile_keys (uuid BLOB NOT NULL PRIMARY KEY, key BLOB NOT NULL)",
        "CREATE TABLE profiles (
            uuid BLOB NOT NULL PRIMARY KEY,
            given_name TEXT,
            family_name TEXT,
            about TEXT,
            about_emoji TEXT,
            avatar TEXT,
            unrestricted_unidentified_access BOOLEAN NOT NULL DEFAULT 0,
            FOREIGN KEY (uuid) REFERENCES profile_keys (uuid) ON DELETE CASCADE
        )",
        "CREATE TABLE profile_avatars (
            uuid BLOB NOT NULL PRIMARY KEY,
            bytes BLOB NOT NULL,
            FOREIGN KEY (uuid) REFERENCES profile_keys (uuid) ON UPDATE CASCADE
        )",
        "CREATE TABLE group_avatars (
            group_master_key BLOB PRIMARY KEY,
            bytes BLOB NOT NULL,
            FOREIGN KEY (group_master_key) REFERENCES groups (master_key) ON DELETE CASCADE
        )",
        "CREATE TABLE threads (
            id INTEGER NOT NULL PRIMARY KEY AUTOINCREMENT,
            group_master_key BLOB UNIQUE,
            recipient_id TEXT UNIQUE
        )",
        "CREATE TABLE thread_messages (
            ts INTEGER NOT NULL,
            thread_id INTEGER NOT NULL,
            sender_service_id TEXT NOT NULL,
            sender_device_id INTEGER NOT NULL,
            destination_service_id TEXT NOT NULL,
            needs_receipt BOOLEAN NOT NULL,
            unidentified_sender BOOLEAN NOT NULL,
            content_body BLOB NOT NULL,
            was_plaintext BOOLEAN NOT NULL,
            PRIMARY KEY (ts, thread_id)
        )",
        "CREATE TABLE base_keys_seen (
            kyber_pre_key_id INTEGER NOT NULL,
            signed_pre_key_id INTEGER NOT NULL,
            identity TEXT NOT NULL CHECK (identity IN ('aci', 'pni')),
            base_key BLOB NOT NULL,
            PRIMARY KEY (identity, kyber_pre_key_id, signed_pre_key_id, base_key)
        )",
        "CREATE TABLE _sqlx_migrations (
            version BIGINT PRIMARY KEY,
            description TEXT NOT NULL,
            installed_on TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
            success BOOLEAN NOT NULL,
            checksum BLOB NOT NULL,
            execution_time BIGINT NOT NULL
        )",
    ];

    const KEPT_COUNTS: &[(&str, &str)] = &[
        ("contacts", "SELECT COUNT(*) FROM contacts"),
        ("groups", "SELECT COUNT(*) FROM groups"),
        ("thread_messages", "SELECT COUNT(*) FROM thread_messages"),
        ("identities", "SELECT COUNT(*) FROM identities"),
        ("pre_keys", "SELECT COUNT(*) FROM pre_keys"),
        ("signed_pre_keys", "SELECT COUNT(*) FROM signed_pre_keys"),
        ("kyber_pre_keys", "SELECT COUNT(*) FROM kyber_pre_keys"),
        ("sender_keys", "SELECT COUNT(*) FROM sender_keys"),
        ("sessions", "SELECT COUNT(*) FROM sessions"),
        ("kv", "SELECT COUNT(*) FROM kv"),
    ];

    async fn one_stored_message(contact: &Contact) -> StoredMessage {
        use sqlx::Row;

        let dir = temp_session_dir("message-bytes");
        let (mut store, _, pool) = open_session_db(&dir).await;
        save_contact_message(&mut store, contact, "kept").await;
        let row = sqlx::query(
            "SELECT m.content_body, m.sender_service_id, m.destination_service_id, m.ts,
                t.recipient_id
                FROM thread_messages m JOIN threads t ON t.id = m.thread_id",
        )
        .fetch_one(&pool)
        .await
        .expect("stored message");
        let stored = StoredMessage {
            content: row.try_get(0).expect("body"),
            sender: row.try_get(1).expect("sender"),
            destination: row.try_get(2).expect("destination"),
            ts: row.try_get(3).expect("ts"),
            recipient: row.try_get(4).expect("recipient"),
        };
        pool.close().await;
        store.close().await.ok();
        let _ = std::fs::remove_dir_all(&dir);
        stored
    }

    async fn write_early_retained_store(
        path: &std::path::Path,
        contact: &Contact,
        message: &StoredMessage,
    ) {
        let url = path.to_str().expect("path");
        let options = super::super::cipher::connect_options(url, true, false).expect("key");
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .expect("pool");
        for sql in EARLY_SCHEMA {
            sqlx::query(*sql)
                .execute(&pool)
                .await
                .expect("early schema");
        }
        for (version, checksum) in EARLY_MIGRATIONS {
            sqlx::query(
                "INSERT INTO _sqlx_migrations (
                    version, description, success, checksum, execution_time
                ) VALUES (?, 'early', 1, ?, 0)",
            )
            .bind(version)
            .bind(hex_bytes(checksum))
            .execute(&pool)
            .await
            .expect("migration row");
        }
        sqlx::query(
            "INSERT INTO contacts (
                uuid, name, profile_key, expire_timer, inbox_position
            ) VALUES (?, 'Ada', ?, 0, 0)",
        )
        .bind(contact.uuid.as_bytes().as_slice())
        .bind([9u8; 32].as_slice())
        .execute(&pool)
        .await
        .expect("contact");
        sqlx::query(
            "INSERT INTO groups (
                master_key, title, avatar, members, pending_members, requesting_members
            ) VALUES (?, 'Kept', '', '[]', '[]', '[]')",
        )
        .bind([8u8; 32].as_slice())
        .execute(&pool)
        .await
        .expect("group");
        sqlx::query("INSERT INTO threads (recipient_id) VALUES (?)")
            .bind(message.recipient.as_slice())
            .execute(&pool)
            .await
            .expect("thread");
        sqlx::query(
            "INSERT INTO thread_messages (
                ts, thread_id, sender_service_id, sender_device_id, destination_service_id,
                needs_receipt, unidentified_sender, content_body, was_plaintext
            ) VALUES (?, 1, ?, 1, ?, 0, 0, ?, 0)",
        )
        .bind(message.ts)
        .bind(&message.sender)
        .bind(&message.destination)
        .bind(message.content.as_slice())
        .execute(&pool)
        .await
        .expect("message");
        sqlx::query(
            "INSERT INTO identities (address, device_id, identity, record) VALUES ('kept', 1, 'aci', ?)",
        )
        .bind([1u8].as_slice())
        .execute(&pool)
        .await
        .expect("identity");
        sqlx::query("INSERT INTO pre_keys (id, identity, record) VALUES (1, 'aci', ?)")
            .bind([2u8].as_slice())
            .execute(&pool)
            .await
            .expect("pre key");
        sqlx::query("INSERT INTO signed_pre_keys (id, identity, record) VALUES (1, 'aci', ?)")
            .bind([3u8].as_slice())
            .execute(&pool)
            .await
            .expect("signed pre key");
        sqlx::query(
            "INSERT INTO kyber_pre_keys (id, identity, record, is_last_resort) VALUES (1, 'aci', ?, 0)",
        )
        .bind([4u8].as_slice())
        .execute(&pool)
        .await
        .expect("kyber pre key");
        sqlx::query(
            "INSERT INTO sender_keys (
                address, device_id, identity, distribution_id, record
            ) VALUES ('kept', 1, 'aci', 'dist', ?)",
        )
        .bind([5u8].as_slice())
        .execute(&pool)
        .await
        .expect("sender key");
        sqlx::query(
            "INSERT INTO sessions (address, device_id, identity, record) VALUES ('kept', 1, 'aci', ?)",
        )
        .bind([6u8].as_slice())
        .execute(&pool)
        .await
        .expect("session");
        sqlx::query("INSERT INTO kv (key, value) VALUES ('identity_keypair_aci', ?)")
            .bind([7u8].as_slice())
            .execute(&pool)
            .await
            .expect("identity key");
        pool.close().await;
    }

    fn hex_bytes(hex: &str) -> Vec<u8> {
        (0..hex.len())
            .step_by(2)
            .map(|index| u8::from_str_radix(&hex[index..index + 2], 16).expect("hex"))
            .collect()
    }

    async fn column_exists(path: &std::path::Path, column: &str) -> bool {
        let sql = match column {
            "server_ts" => {
                "SELECT COUNT(*) FROM pragma_table_info('thread_messages') WHERE name = 'server_ts'"
            }
            "device_id" => {
                "SELECT COUNT(*) FROM pragma_table_info('identities') WHERE name = 'device_id'"
            }
            _ => panic!("unknown column"),
        };
        let pool = open_readonly_pool(path).await;
        let count: i64 = sqlx::query_scalar(sql)
            .fetch_one(&pool)
            .await
            .expect("column");
        pool.close().await;
        count > 0
    }

    async fn retained_kept_rows(path: &std::path::Path) -> KeptRows {
        let pool = open_readonly_pool(path).await;
        let mut counts = Vec::new();
        for (table, sql) in KEPT_COUNTS {
            let count: i64 = sqlx::query_scalar(*sql)
                .fetch_one(&pool)
                .await
                .unwrap_or_else(|_| panic!("count {table}"));
            counts.push((*table, count));
        }
        let messages: Vec<Vec<u8>> =
            sqlx::query_scalar("SELECT content_body FROM thread_messages ORDER BY ts, thread_id")
                .fetch_all(&pool)
                .await
                .expect("messages");
        let key_rows: i64 = sqlx::query_scalar(
            "SELECT \
                (SELECT COUNT(*) FROM pre_keys) \
                + (SELECT COUNT(*) FROM signed_pre_keys) \
                + (SELECT COUNT(*) FROM kyber_pre_keys) \
                + (SELECT COUNT(*) FROM sender_keys) \
                + (SELECT COUNT(*) FROM sessions) \
                + (SELECT COUNT(*) FROM kv WHERE key = 'identity_keypair_aci')",
        )
        .fetch_one(&pool)
        .await
        .expect("keys");
        pool.close().await;
        KeptRows {
            counts,
            messages,
            key_rows,
        }
    }

    async fn open_readonly_pool(path: &std::path::Path) -> sqlx::SqlitePool {
        let url = path.to_str().expect("path");
        let options = super::super::cipher::connect_options(url, false, true).expect("key");
        sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .expect("pool")
    }

    async fn account_rows(path: &std::path::Path) -> AccountRows {
        let url = path.to_str().expect("path");
        let pool = open_test_pool(url).await;
        let contacts: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM contacts")
            .fetch_one(&pool)
            .await
            .expect("contacts");
        let groups: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM groups")
            .fetch_one(&pool)
            .await
            .expect("groups");
        let messages: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM thread_messages")
            .fetch_one(&pool)
            .await
            .expect("messages");
        let profiles: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM profiles")
            .fetch_one(&pool)
            .await
            .expect("profiles");
        pool.close().await;
        AccountRows {
            contacts,
            groups,
            messages,
            profiles,
        }
    }

    async fn registration_rows(path: &std::path::Path) -> i64 {
        let url = path.to_str().expect("path");
        let pool = open_test_pool(url).await;
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM kv WHERE key = 'registration'")
            .fetch_one(&pool)
            .await
            .expect("registration");
        pool.close().await;
        count
    }

    fn named_contact(id: u128, name: &str) -> Contact {
        Contact {
            uuid: Uuid::from_u128(id),
            phone_number: None,
            name: name.into(),
            verified: Default::default(),
            profile_key: vec![1; 32],
            expire_timer: 0,
            expire_timer_version: 2,
            inbox_position: 0,
            avatar: None,
        }
    }

    async fn save_contact_message(store: &mut SqliteStore, contact: &Contact, body: &str) {
        let thread = Thread::Contact(ServiceId::Aci(contact.uuid.into()));
        store.save_contact(contact).await.expect("contact");
        store
            .save_message(
                &thread,
                envelope(
                    contact.uuid,
                    DataMessage {
                        body: Some(body.into()),
                        ..Default::default()
                    },
                ),
            )
            .await
            .expect("history");
    }

    async fn collect_events(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<AdapterEvent>,
    ) -> Vec<AdapterEvent> {
        let mut events = Vec::new();
        while let Some(event) = rx.recv().await {
            events.push(event);
        }
        events
    }

    fn kept_contact() -> Contact {
        Contact {
            uuid: Uuid::from_u128(9),
            phone_number: None,
            name: "Ada".into(),
            verified: Default::default(),
            profile_key: vec![9; 32],
            expire_timer: 0,
            expire_timer_version: 2,
            inbox_position: 0,
            avatar: None,
        }
    }

    fn kept_group() -> Group {
        Group {
            title: "Kept".into(),
            avatar: String::new(),
            disappearing_messages_timer: None,
            access_control: None,
            revision: 0,
            members: Vec::new(),
            pending_members: Vec::new(),
            requesting_members: Vec::new(),
            invite_link_password: Vec::new(),
            description: None,
        }
    }

    async fn contact_names_of(store: &SqliteStore) -> Vec<String> {
        let contacts = store.contacts().await.expect("contacts");
        contacts
            .map(|contact| contact.expect("contact decodes").name)
            .collect()
    }

    async fn group_titles_of(store: &SqliteStore) -> Vec<String> {
        let groups = store.groups().await.expect("groups");
        groups
            .map(|group| group.expect("group decodes").1.title)
            .collect()
    }

    fn registration_for(aci: Uuid) -> String {
        REJECTED_REGISTRATION.replacen("11111111-1111-1111-1111-111111111111", &aci.to_string(), 1)
    }

    /// A live file or a pending file is a saved store. A retained folder
    /// alone is not. The check does not open the file.
    #[test]
    fn a_pending_file_is_a_saved_store_and_retained_alone_is_not() {
        let dir = std::env::temp_dir().join(format!(
            "thinwire-signal-present-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("dir");
        assert!(
            !session_store_present(&dir),
            "an empty folder is not a store"
        );
        let retained = dir.join(RETAINED_DIR).join("aci");
        std::fs::create_dir_all(&retained).expect("retained");
        std::fs::write(retained.join("session.sqlite"), b"x").expect("retained file");
        assert!(
            !session_store_present(&dir),
            "a retained file alone is not the live store"
        );
        std::fs::write(super::pending_store_path(&dir), b"x").expect("pending");
        assert!(
            session_store_present(&dir),
            "a pending file is a saved store"
        );
        std::fs::remove_file(super::pending_store_path(&dir)).expect("drop pending");
        assert!(!session_store_present(&dir));
        std::fs::write(super::sqlite_store_path(&dir), b"x").expect("live");
        assert!(
            session_store_present(&dir),
            "the live file is a saved store"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A store file is a linked account. A key denial marks it linked, then
    /// reports the denial. A first link has no file, so it stays unlinked.
    #[test]
    fn a_saved_store_key_denial_keeps_the_account_linked() {
        let saved = events_of(LinkedEnd::KeychainDenied { saved: true });
        let states: Vec<AccountState> = saved
            .iter()
            .filter_map(|event| match event {
                AdapterEvent::Account { state, .. } => Some(*state),
                _ => None,
            })
            .collect();
        assert_eq!(states, vec![AccountState::Linked]);
        assert!(saved.iter().any(|event| matches!(
            event,
            AdapterEvent::StoreAccess {
                reason: thinwire_protocol::StoreAccessReason::KeychainDenied,
                ..
            }
        )));
        let first = events_of(LinkedEnd::KeychainDenied { saved: false });
        assert!(!first.iter().any(|event| matches!(
            event,
            AdapterEvent::Account {
                state: AccountState::Linked,
                ..
            }
        )));
        assert!(first.iter().any(|event| matches!(
            event,
            AdapterEvent::StoreAccess {
                reason: thinwire_protocol::StoreAccessReason::KeychainDenied,
                ..
            }
        )));
    }

    /// A failed move is a status line. It does not unlink and it is not a wrong key.
    #[test]
    fn a_failed_move_aside_does_not_unlink() {
        let events = events_of(LinkedEnd::MoveFailed);
        assert_eq!(events.len(), 1, "{events:?}");
        assert!(events.iter().any(|event| matches!(
            event,
            AdapterEvent::Status {
                status: AdapterStatus::Error,
                detail,
                ..
            } if detail == thinwire_protocol::signal_key_wrong_kept()
        )));
        assert!(!events.iter().any(|event| matches!(
            event,
            AdapterEvent::Account { .. } | AdapterEvent::StoreAccess { .. }
        )));
    }

    /// #174 item 14: a worker failure is `Unlinked` only.
    #[test]
    fn a_worker_failure_does_not_end_the_account() {
        let network =
            presage::Error::<std::io::Error>::IoError(std::io::Error::other("store closed"));
        assert!(!device_removed(&network));
        let events = events_of(LinkedEnd::Stopped);
        assert!(!account_ended(&events), "{events:?}");
        assert!(events.iter().any(|event| matches!(
            event,
            AdapterEvent::Account {
                protocol: ProtocolId::Signal,
                state: AccountState::Unlinked,
            }
        )));
        let none = events_of(LinkedEnd::Superseded);
        assert!(
            none.is_empty(),
            "cancel and shutdown emit no account end from the worker: {none:?}"
        );
        let absent = events_of(LinkedEnd::Absent);
        assert!(
            absent.is_empty(),
            "a remembered notice with no registration emits nothing: {absent:?}"
        );
    }

    /// A remembered notice loads a registration and does not start a QR link.
    /// A link the user starts still provisions when the store is new.
    #[test]
    fn a_remembered_notice_opens_a_registered_store_and_stays_idle_otherwise() {
        assert_eq!(launch_open(true, true), LaunchOpen::Existing);
        assert_eq!(launch_open(false, true), LaunchOpen::Idle);
        assert_eq!(launch_open(true, false), LaunchOpen::Existing);
        assert_eq!(launch_open(false, false), LaunchOpen::Provision);
        let dir = std::env::temp_dir().join(format!(
            "thinwire-signal-resume-absent-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        assert!(
            !sqlite_store_path(&dir).exists(),
            "a resume must not need a new session file"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A crash can move `session.sqlite` aside and leave a registered
    /// `session.sqlite.pending`. Resume loads that registration. It does not
    /// start a QR link, and it does not end as [`LinkedEnd::Absent`].
    /// No store file still ends as [`LinkedEnd::Absent`].
    ///
    /// [`run`] reads the process session folder, then [`run_linked`] enters
    /// the receive loop. That loop opens a socket to Signal. This test calls
    /// [`open_linked_store`], which is the function [`run_linked`] calls
    /// after the same guard.
    #[tokio::test]
    async fn a_remembered_notice_resumes_when_only_the_pending_link_file_is_on_disk() {
        let dir = temp_session_dir("resume-pending-only");
        assert!(
            !sqlite_store_path(&dir).exists(),
            "the crash leaves no session file"
        );
        let (pending, _pending_url, pending_pool) = open_pending_db(&dir).await;
        insert_registration(&pending_pool, REJECTED_REGISTRATION).await;
        let linked = registered_aci(&pending).await;
        pending_pool.close().await;
        pending.close().await.ok();
        assert!(
            pending_store_path(&dir).is_file(),
            "the pending link file is the only store file"
        );
        assert!(!sqlite_store_path(&dir).exists());

        let session = Arc::new(Session::new());
        session.set_resume_only(true);
        let (token, _wake) = session.begin_attempt();
        let (events, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let opened = open_linked_store(&session, token, &events, &dir, session.resume_only()).await;
        let manager = match opened {
            Ok(manager) => manager,
            Err(LinkedEnd::Absent) => panic!("resume ends as Absent"),
            Err(_) => panic!("resume does not open the registration"),
        };
        assert!(
            manager.store().is_registered().await,
            "the pending registration is now the session"
        );
        assert_eq!(manager.registration_data().service_ids.aci, linked);
        assert_eq!(
            launch_open(manager.store().is_registered().await, true),
            LaunchOpen::Existing,
            "resume loads this registration and does not start a QR link"
        );
        let mut saw_qr = false;
        while let Ok(event) = rx.try_recv() {
            if matches!(event, AdapterEvent::SignalQr { .. }) {
                saw_qr = true;
            }
        }
        assert!(!saw_qr, "resume does not emit a QR code");
        assert!(
            sqlite_store_path(&dir).is_file(),
            "the pending link file is now the session file"
        );
        assert!(
            !pending_store_path(&dir).exists(),
            "the pending link file is gone"
        );
        manager.store().close().await.ok();

        let neither = temp_session_dir("resume-no-store");
        let idle = Arc::new(Session::new());
        idle.set_resume_only(true);
        let (idle_token, _idle_wake) = idle.begin_attempt();
        let (idle_events, _idle_rx) = tokio::sync::mpsc::unbounded_channel();
        assert!(
            matches!(
                open_linked_store(
                    &idle,
                    idle_token,
                    &idle_events,
                    &neither,
                    idle.resume_only(),
                )
                .await,
                Err(LinkedEnd::Absent)
            ),
            "resume with no store file ends as Absent"
        );
        assert!(!sqlite_store_path(&neither).exists());
        assert!(!pending_store_path(&neither).exists());

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&neither);
    }

    /// A retained publish that has not finished does not hold the live open.
    /// The open returns while the publish is still waiting. The publish
    /// then sends its bracket lines.
    #[tokio::test]
    async fn a_prelink_publish_does_not_block_the_live_open() {
        let dir = temp_session_dir("prelink-hold");
        let (store, _url, pool) = open_session_db(&dir).await;
        insert_registration(&pool, REJECTED_REGISTRATION).await;
        pool.close().await;
        store.close().await.ok();
        std::fs::create_dir_all(dir.join(RETAINED_DIR)).expect("dir");

        let session = Arc::new(Session::new());
        session.set_resume_only(true);
        let hold = session.hold_prelink_publish();
        let (token, _wake) = session.begin_attempt();
        let (events, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let opened = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            open_linked_store(&session, token, &events, &dir, true),
        )
        .await
        .expect("the live open does not wait for the retained publish");
        let Ok(manager) = opened else {
            panic!("the registered store opens");
        };
        // The open says it is opening the saved session. That line is not
        // the retained publish. The publish is still held.
        let early: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert!(
            early.iter().all(|event| !matches!(
                event,
                AdapterEvent::Status { detail, .. }
                    if detail == SIGNAL_RETAINED_RESET || detail == SIGNAL_RETAINED_SETTLED
            )),
            "the retained publish has not sent while it is held: {early:?}"
        );
        manager.store().close().await.ok();

        hold.notify_one();
        drop(events);
        let published =
            tokio::time::timeout(std::time::Duration::from_secs(10), collect_events(&mut rx))
                .await
                .expect("the retained publish finishes after the live open");
        assert!(
            published.iter().any(|event| matches!(
                event,
                AdapterEvent::Status { detail, .. } if detail == SIGNAL_RETAINED_RESET
            )) && published.iter().any(|event| matches!(
                event,
                AdapterEvent::Status { detail, .. } if detail == SIGNAL_RETAINED_SETTLED
            )),
            "the publish still brackets the stores: {published:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A crash during provisioning can leave an unfinished pending file and
    /// no session file. Resume does not rename that file, and it does not
    /// create `session.sqlite`.
    #[tokio::test]
    async fn a_resume_does_not_adopt_an_unfinished_pending_file() {
        let dir = temp_session_dir("resume-pending-unfinished");
        let (pending, _pending_url, pending_pool) = open_pending_db(&dir).await;
        assert!(
            !pending.is_registered().await,
            "the pending file has no registration"
        );
        pending_pool.close().await;
        pending.close().await.ok();

        let session = Arc::new(Session::new());
        session.set_resume_only(true);
        let (token, _wake) = session.begin_attempt();
        let (events, _rx) = tokio::sync::mpsc::unbounded_channel();
        assert!(
            matches!(
                open_linked_store(&session, token, &events, &dir, true).await,
                Err(LinkedEnd::Absent)
            ),
            "resume with an unfinished pending file ends as Absent"
        );
        assert!(
            !sqlite_store_path(&dir).exists(),
            "resume creates no session file"
        );
        assert!(
            pending_store_path(&dir).is_file(),
            "the unfinished pending file stays"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A pending link for another account stays on disk. The log names no
    /// account id. An unreadable pending file stays, and that log is the
    /// same kind of line.
    #[tokio::test(flavor = "current_thread")]
    async fn a_pending_link_for_another_account_is_logged_without_an_id() {
        let dir = temp_session_dir("pending-other-account");
        let aci_a = Uuid::from_u128(0xaaa0_0000_0000_0000_0000_0000_0000_0001);
        let aci_b = Uuid::from_u128(0xbbb0_0000_0000_0000_0000_0000_0000_0002);
        let (store, _url, pool) = open_session_db(&dir).await;
        insert_registration(&pool, &registration_for(aci_a)).await;
        pool.close().await;
        store.close().await.ok();
        let (pending, _pending_url, pending_pool) = open_pending_db(&dir).await;
        insert_registration(&pending_pool, &registration_for(aci_b)).await;
        pending_pool.close().await;
        pending.close().await.ok();

        let (bytes, guard) = capture_logs();
        tracing::callsite::rebuild_interest_cache();
        recover_pending_link(&dir)
            .await
            .expect("a different account stays pending");
        let log = logged(&bytes);
        drop(guard);
        assert!(
            log.contains(PENDING_LINK_LEFT),
            "the kept pending link is logged: {log}"
        );
        assert!(
            !log.contains(&aci_a.to_string()) && !log.contains(&aci_b.to_string()),
            "the log has no account id: {log}"
        );
        assert!(pending_store_path(&dir).is_file(), "the pending file stays");
        assert!(sqlite_store_path(&dir).is_file(), "the live store stays");

        let unreadable = temp_session_dir("pending-unreadable");
        let (live, _live_url, live_pool) = open_session_db(&unreadable).await;
        live_pool.close().await;
        live.close().await.ok();
        std::fs::write(pending_store_path(&unreadable), b"not a database").expect("pending");
        let (bytes, guard) = capture_logs();
        tracing::callsite::rebuild_interest_cache();
        recover_pending_link(&unreadable)
            .await
            .expect("an unreadable pending file stays");
        let log = logged(&bytes);
        drop(guard);
        assert!(
            log.contains(PENDING_LINK_NOT_READ),
            "an unreadable pending file is logged: {log}"
        );
        assert!(
            pending_store_path(&unreadable).is_file(),
            "the unreadable file stays"
        );
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&unreadable);
    }

    /// A crash can leave `.<name>.<pid>.tmp` in a retained directory.
    /// Removal deletes that file, then removes the directory.
    #[test]
    fn a_retained_dir_removal_drops_a_stale_temp_file() {
        let dir = temp_session_dir("retained-stale-temp");
        let aside = dir.join(RETAINED_DIR).join("unstored");
        std::fs::create_dir_all(&aside).expect("dir");
        std::fs::write(aside.join(".slot.99.tmp"), "1\n").expect("temp");
        std::fs::write(aside.join(RETAINED_SLOT_FILE), "4\n").expect("slot");
        remove_retained_tree(&aside).expect("the directory is removed");
        assert!(
            !aside.exists(),
            "a stale temp file does not keep the directory"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A crash registered the pending file and left `session.sqlite` with no
    /// registration. Resume places that link and opens it. It does not stay
    /// idle, and it does not start a QR link.
    #[tokio::test]
    async fn a_remembered_notice_places_a_registered_pending_store() {
        let dir = temp_session_dir("resume-pending");
        let (store, url, pool) = open_session_db(&dir).await;
        assert!(
            !store.is_registered().await,
            "the session file has no registration"
        );
        pool.close().await;
        store.close().await.ok();

        let (pending, _pending_url, pending_pool) = open_pending_db(&dir).await;
        insert_registration(&pending_pool, REJECTED_REGISTRATION).await;
        let linked = registered_aci(&pending).await;
        pending_pool.close().await;
        pending.close().await.ok();

        recover_pending_link(&dir)
            .await
            .expect("resume places the finished pending link");

        let store = open_signal_store(&url).await.expect("placed store");
        assert!(
            store.is_registered().await,
            "the pending registration is now the session"
        );
        assert_eq!(registered_aci(&store).await, linked);
        assert_eq!(
            launch_open(store.is_registered().await, true),
            LaunchOpen::Existing,
            "a remembered notice loads this registration and does not start a QR link"
        );
        assert!(
            !pending_store_path(&dir).exists(),
            "the pending link is placed in the session store"
        );
        store.close().await.ok();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #174 item 14: the worker itself fails (the session folder cannot be
    /// created). `run` emits `Unlinked`. It does not emit `AccountEnded`.
    #[tokio::test(flavor = "current_thread")]
    async fn a_worker_run_that_cannot_open_the_store_emits_no_account_ended() {
        let blocker = std::env::temp_dir().join(format!(
            "thinwire-signal-worker-fail-{}",
            std::process::id()
        ));
        std::fs::write(&blocker, b"not a directory").expect("blocker file");
        let dir = blocker.join("session");
        super::super::path::set_test_session_dir(Some(dir));
        let session = Arc::new(Session::new());
        let (token, wake) = session.begin_attempt();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        // A fresh session still opens the store. `resume_only` would stop
        // first when no session file exists, and this failure would not run.
        super::run(session, token, wake, tx, false).await;
        super::super::path::set_test_session_dir(None);
        let _ = std::fs::remove_file(&blocker);
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        assert!(
            !account_ended(&events),
            "a worker failure does not end the account: {events:?}"
        );
        assert!(
            events.iter().any(|event| matches!(
                event,
                AdapterEvent::Account {
                    protocol: ProtocolId::Signal,
                    state: AccountState::Unlinked,
                }
            )),
            "the worker stops as unlinked: {events:?}"
        );
        assert!(
            events.iter().any(|event| matches!(
                event,
                AdapterEvent::Status {
                    protocol: ProtocolId::Signal,
                    status: AdapterStatus::Error,
                    ..
                }
            )),
            "the worker reports the store failure: {events:?}"
        );
    }

    /// #174 item 14: a dropped receive stream reconnects. It does not end
    /// the account.
    #[test]
    fn a_reconnect_does_not_end_the_account() {
        use presage::libsignal_service::prelude::ServiceError;

        let network =
            presage::Error::<std::io::Error>::IoError(std::io::Error::other("connection reset"));
        let mut receive = ReceiveLoop::new();
        let mut seen = false;
        assert!(matches!(
            classify_open(&network, true, &mut receive, &mut seen),
            OpenStop::Reconnect { .. }
        ));
        assert_eq!(
            receive.on_item(true, true),
            StreamPoll::Reconnect {
                after: super::super::reconnect::RECONNECT_BACKOFF * 2
            },
            "the stream end waits, then opens again"
        );
        let removed = presage::Error::<std::io::Error>::ServiceError(ServiceError::Unauthorized);
        assert!(
            matches!(
                classify_open(&removed, true, &mut receive, &mut seen),
                OpenStop::Confirm
            ),
            "an unauthorized open retries once; it is not a reconnect"
        );
    }

    #[tokio::test]
    async fn a_retry_after_cancel_keeps_running() {
        let session = Session::new();
        let (first, first_wake) = session.begin_attempt();
        session.cancel_attempt();
        assert!(!session.is_current(first));
        let (retry, retry_wake) = session.begin_attempt();
        first_wake.notify_one();
        let pending =
            tokio::time::timeout(std::time::Duration::from_millis(50), retry_wake.notified()).await;
        assert!(pending.is_err(), "the retry must not see the old cancel");
        assert!(session.is_current(retry));
    }

    #[tokio::test]
    async fn cancel_during_start_stops_only_that_attempt() {
        let session = Session::new();
        let (first, first_wake) = session.begin_attempt();
        let waiting = Arc::clone(&first_wake);
        let handle = tokio::spawn(async move {
            waiting.notified().await;
        });
        session.cancel_attempt();
        tokio::time::timeout(std::time::Duration::from_secs(2), handle)
            .await
            .expect("that attempt stops")
            .expect("task");
        assert!(!session.is_current(first));
        let (second, second_wake) = session.begin_attempt();
        let pending =
            tokio::time::timeout(std::time::Duration::from_millis(50), second_wake.notified())
                .await;
        assert!(pending.is_err(), "the next attempt stays up");
        assert!(session.is_current(second));
    }

    #[test]
    fn an_unknown_direct_thread_gets_a_row_before_the_message() {
        let contact = Uuid::from_u128(0x1111_1111_1111_1111_1111_1111_1111_1111);
        let content = envelope(
            contact,
            DataMessage {
                body: Some("hello from a new thread".into()),
                ..Default::default()
            },
        );
        let mut names = HashMap::new();
        names.insert(contact.to_string(), "Ada".into());
        let events = events_for(&content, &names);
        assert!(matches!(
            events.first(),
            Some(AdapterEvent::ConversationUpsert { conversation })
                if conversation.id == contact.to_string()
                    && conversation.title == "Ada"
                    && !conversation.is_group
                    && !conversation.placeholder
        ));
        assert!(matches!(events.get(1), Some(AdapterEvent::User { .. })));
        assert!(matches!(
            events.get(2),
            Some(AdapterEvent::MessageReceived { message })
                if message.conversation_id == contact.to_string()
                    && message.body == "hello from a new thread"
        ));
    }

    #[test]
    fn an_unknown_group_thread_gets_a_row_before_the_message() {
        let sender = Uuid::from_u128(0x2222_2222_2222_2222_2222_2222_2222_2222);
        let key = vec![0x11; 32];
        let content = envelope(
            sender,
            DataMessage {
                body: Some("in the group".into()),
                group_v2: Some(GroupContextV2 {
                    master_key: Some(key.clone()),
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
        let events = events_for(&content, &HashMap::new());
        let id = super::super::group::group_id(&key);
        assert!(matches!(
            events.first(),
            Some(AdapterEvent::ConversationUpsert { conversation })
                if conversation.id == id && conversation.is_group && !conversation.placeholder
        ));
        assert!(matches!(events.get(1), Some(AdapterEvent::User { .. })));
        assert!(matches!(
            events.get(2),
            Some(AdapterEvent::MessageReceived { message })
                if message.conversation_id == id && message.body == "in the group"
        ));
    }

    #[test]
    fn a_known_thread_refreshes_the_row_before_the_message() {
        let contact = Uuid::from_u128(0x1111_1111_1111_1111_1111_1111_1111_1111);
        let content = envelope(
            contact,
            DataMessage {
                body: Some("second line".into()),
                ..Default::default()
            },
        );
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut known = HashSet::new();
        known.insert(contact.to_string());
        let mut unread = HashMap::new();
        let mut rows = HashMap::new();
        emit_incoming(
            &tx,
            &content,
            &HashMap::new(),
            &HashMap::new(),
            &mut known,
            &mut unread,
            None,
            &mut rows,
            None,
        );
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        assert!(matches!(
            events.first(),
            Some(AdapterEvent::ConversationUpsert { conversation })
                if conversation.id == contact.to_string()
                    && conversation.preview == "second line"
                    && conversation.last_at == conversation.order
                    && conversation.order > 0
        ));
        assert!(matches!(events.get(1), Some(AdapterEvent::User { .. })));
        assert!(matches!(
            events.get(2),
            Some(AdapterEvent::MessageReceived { message })
                if message.body == "second line"
        ));
    }

    /// `(store timestamp, row)`. Newest first. A row is skipped on `Err` or
    /// `Ok(None)`. `Ok(Some)` is a readable message whose value is its id.
    fn page_before(
        rows_newest_first: &[(u64, Result<Option<u64>, ()>)],
        before: u64,
    ) -> (Vec<u64>, bool, usize, Option<HistoryStoreCursor>) {
        let rows: Vec<(u64, Result<Option<u64>, ()>)> = rows_newest_first
            .iter()
            .copied()
            .filter(|(ts, _)| *ts < before)
            .collect();
        let mut page = NewestBound::new(HISTORY_PAGE);
        let mut good = 0usize;
        let mut skips = SkipRuns::new();
        let mut oldest_scanned: Option<u64> = None;
        let mut seen = HashSet::new();
        let mut index = 0usize;
        let mut hit_cap = false;
        let mut exhausted = false;
        loop {
            if seen.len() >= HISTORY_SCAN_CAP {
                hit_cap = true;
                break;
            }
            if good >= HISTORY_READ_LIMIT {
                break;
            }
            if index >= rows.len() {
                exhausted = true;
                break;
            }
            let ask = (HISTORY_SCAN_CAP - seen.len()).min(HISTORY_READ_LIMIT);
            let end = (index + ask).min(rows.len());
            let batch = &rows[index..end];
            assert!(
                batch.len() <= HISTORY_READ_LIMIT,
                "each store read stays bounded"
            );
            let stamps: Vec<u64> = batch.iter().map(|(ts, _)| *ts).collect();
            let fresh = observe_history_rows(&mut seen, &stamps);
            for ts in fresh {
                oldest_scanned = Some(oldest_scanned.map_or(ts, |old| old.min(ts)));
                let row = rows
                    .iter()
                    .find(|(stamp, _)| *stamp == ts)
                    .map(|(_, row)| *row)
                    .expect("scanned row");
                let kept_id = match row {
                    Ok(Some(value)) => Some(format!("{value}:a")),
                    Ok(None) | Err(()) => None,
                };
                let kept = note_history_row(&mut page, row, before, None, |value| {
                    (*value, format!("{value}:a"))
                });
                if kept {
                    good += 1;
                    if let Some(id) = kept_id {
                        skips.kept(id);
                    }
                } else if kept_id.is_none() {
                    skips.skip();
                }
            }
            index = end;
            if matches!(
                history_read_after(good, batch.len(), seen.len(), index >= rows.len()),
                HistoryRead::Stop
            ) {
                if seen.len() >= HISTORY_SCAN_CAP && good < HISTORY_READ_LIMIT {
                    hit_cap = true;
                } else if batch.len() < ask {
                    exhausted = true;
                }
                break;
            }
        }
        let shown = page.ids();
        let (kept, overflow) = page.finish(true);
        let resume =
            hit_cap && good <= HISTORY_PAGE && oldest_scanned.is_some_and(|ts| ts < before);
        let more = history_page_more(hit_cap, exhausted, kept.is_empty(), resume)
            || (!kept.is_empty() && overflow);
        let cursor = cursor_for_page(oldest_scanned, resume, more, skips, &shown);
        (kept, more, seen.len(), cursor)
    }

    #[test]
    fn three_corrupt_rows_still_fill_the_page_and_a_cap_page_resumes() {
        let mut rows = Vec::new();
        for ts in (1..=200).rev() {
            if ts >= 198 {
                rows.push((ts, Err(())));
            } else {
                rows.push((ts, Ok(Some(ts))));
            }
        }
        let (page, more, scanned, _) = page_before(&rows, u64::MAX);
        assert_eq!(page.len(), HISTORY_PAGE);
        assert!(more, "older stored rows stay reachable");
        assert!(scanned <= HISTORY_SCAN_CAP);
        assert_eq!(page.last().copied(), Some(197));
        assert!(!page.contains(&198));

        let corrupt: Vec<_> = (0..HISTORY_SCAN_CAP + HISTORY_READ_LIMIT)
            .map(|index| {
                let ts = 10_000 - index as u64;
                (ts, Err(()))
            })
            .collect();
        let (page, more, scanned, cursor) = page_before(&corrupt, u64::MAX);
        assert!(page.is_empty());
        assert_eq!(scanned, HISTORY_SCAN_CAP);
        let cursor = cursor.expect("the cap page names where to resume");
        assert!(more, "an empty page at the cap stays open");
        assert!(cursor.resume);
        assert_eq!(cursor.skipped, HISTORY_SCAN_CAP as u32);
        assert!(cursor.before_ms < u64::MAX);
    }

    /// How many SQL reads one older page takes. The cursor row is not a page
    /// row. An inclusive read puts it in the first batch and then drops it, so
    /// a full batch stays one short of the limit and reads again.
    fn sql_reads_for_older_page(store_newest_first: &[u64], cursor: u64) -> usize {
        let rows: Vec<u64> = store_newest_first
            .iter()
            .copied()
            .filter(|ts| *ts < cursor || (*ts == cursor && HISTORY_SQL_INCLUDES_CURSOR))
            .collect();
        let mut reads = 0usize;
        let mut good = 0usize;
        let mut scanned = 0usize;
        let mut index = 0usize;
        loop {
            if scanned >= HISTORY_SCAN_CAP || good >= HISTORY_READ_LIMIT {
                break;
            }
            if index >= rows.len() {
                break;
            }
            reads += 1;
            let ask = (HISTORY_SCAN_CAP - scanned).min(HISTORY_READ_LIMIT);
            let end = (index + ask).min(rows.len());
            let batch = &rows[index..end];
            index = end;
            scanned += batch.len();
            for ts in batch {
                if *ts < cursor {
                    good += 1;
                }
            }
            if matches!(
                history_read_after(good, batch.len(), scanned, false),
                HistoryRead::Stop
            ) {
                break;
            }
        }
        reads
    }

    #[test]
    fn a_full_first_batch_does_exactly_one_sql_read() {
        let cursor = 200u64;
        let store: Vec<u64> = (1..=cursor).rev().collect();
        assert_eq!(sql_reads_for_older_page(&store, cursor), 1);
    }

    #[test]
    fn a_run_past_the_cap_continues_from_a_new_cursor() {
        let mut rows = Vec::new();
        for ts in (1_001..=1_300).rev() {
            rows.push((ts, Err(())));
        }
        for ts in (996..=1_000).rev() {
            rows.push((ts, Ok(Some(ts))));
        }
        let mut before = 10_000u64;
        let mut skipped = 0u32;
        let mut asked = Vec::new();
        let mut page = Vec::new();
        for _ in 0..6 {
            assert!(
                !asked.contains(&before),
                "no request repeats the same cursor"
            );
            asked.push(before);
            let (kept, more, _, cursor) = page_before(&rows, before);
            if let Some(cursor) = cursor.as_ref() {
                assert!(cursor.before_ms < before, "the store cursor moves older");
                skipped = skipped.saturating_add(cursor.skipped);
                if cursor.resume {
                    before = cursor.before_ms;
                }
            }
            if !kept.is_empty() {
                page = kept;
                assert!(more || skipped == 300);
                break;
            }
            assert!(more, "an empty page at the cap stays open");
            assert!(
                cursor.is_some_and(|cursor| cursor.resume),
                "an empty cap page resumes from the store"
            );
        }
        assert_eq!(page, vec![996, 997, 998, 999, 1_000]);
        assert_eq!(skipped, 300, "every unreadable row is counted once");
        assert!(asked.len() > 1);
        assert_ne!(asked[0], asked[1]);
    }

    #[test]
    fn an_empty_page_at_exactly_208_rows_reaches_the_good_rows() {
        let mut rows = Vec::new();
        for ts in (1_001..=1_208).rev() {
            rows.push((ts, Err(())));
        }
        for ts in (996..=1_000).rev() {
            rows.push((ts, Ok(Some(ts))));
        }
        let (page, more, scanned, cursor) = page_before(&rows, 10_000);
        assert!(page.is_empty());
        assert_eq!(scanned, HISTORY_SCAN_CAP);
        assert_eq!(HISTORY_SCAN_CAP, 208);
        let cursor = cursor.expect("cursor");
        assert!(more && cursor.resume);
        assert_eq!(cursor.skipped, 208);
        let (page, _, _, next) = page_before(&rows, cursor.before_ms);
        assert_eq!(page, vec![996, 997, 998, 999, 1_000]);
        assert!(next.is_none_or(|cursor| cursor.skipped == 0));
    }

    #[test]
    fn a_skip_between_readable_rows_names_the_newer_message() {
        let rows = vec![
            (8_000, Ok(Some(8_000))),
            (7_000, Err(())),
            (6_000, Ok(Some(6_000))),
            (5_500, Err(())),
            (5_400, Err(())),
            (5_000, Ok(Some(5_000))),
        ];
        let (page, more, _, cursor) = page_before(&rows, 9_000);
        assert_eq!(page, vec![5_000, 6_000, 8_000]);
        assert!(!more);
        let cursor = cursor.expect("the skips are on this page");
        assert_eq!(cursor.skipped, 3);
        assert_eq!(cursor.runs.len(), 2);
        assert_eq!(cursor.runs[0].after_id.as_deref(), Some("8000:a"));
        assert_eq!(cursor.runs[0].skipped, 1);
        assert_eq!(cursor.runs[1].after_id.as_deref(), Some("6000:a"));
        assert_eq!(cursor.runs[1].skipped, 2);
    }

    #[test]
    fn a_trailing_skip_on_an_open_page_is_left_for_the_next_read() {
        let mut rows = Vec::new();
        for ts in (1..=(HISTORY_PAGE as u64 + 1)).rev() {
            rows.push((ts + 10, Ok(Some(ts + 10))));
        }
        rows.push((1, Err(())));
        let (page, more, _, cursor) = page_before(&rows, u64::MAX);
        assert_eq!(page.len(), HISTORY_PAGE);
        assert!(more);
        assert!(
            cursor.is_none_or(|cursor| cursor.skipped == 0 && cursor.runs.is_empty()),
            "the older skip is scanned again with the next page"
        );
    }

    #[test]
    fn an_oldest_unreadable_run_stays_on_the_last_page() {
        let rows = vec![
            (8_000, Ok(Some(8_000))),
            (1_000, Err(())),
            (999, Err(())),
            (998, Err(())),
        ];
        let (page, more, _, cursor) = page_before(&rows, 9_000);
        assert_eq!(page, vec![8_000]);
        assert!(!more, "the store ends after the unreadable rows");
        let cursor = cursor.expect("the oldest run is not dropped");
        assert_eq!(cursor.skipped, 3);
        assert_eq!(cursor.runs.len(), 1);
        assert_eq!(cursor.runs[0].after_id.as_deref(), Some("8000:a"));
        assert_eq!(cursor.runs[0].skipped, 3);
    }

    #[test]
    fn a_run_across_a_page_edge_is_counted_once() {
        let mut rows = Vec::new();
        for ts in (1_000..1_000 + HISTORY_PAGE as u64).rev() {
            rows.push((ts, Ok(Some(ts))));
        }
        for ts in (996..=999).rev() {
            rows.push((ts, Err(())));
        }
        for ts in (993..=995).rev() {
            rows.push((ts, Ok(Some(ts))));
        }
        let (page, more, _, cursor) = page_before(&rows, 10_000);
        assert_eq!(page.len(), HISTORY_PAGE);
        assert!(more);
        let first_skipped = cursor.as_ref().map(|cursor| cursor.skipped).unwrap_or(0);
        assert_eq!(first_skipped, 0, "page one leaves the trailing run off");
        let oldest = page[0];
        let (older, older_more, _, next) = page_before(&rows, oldest);
        assert_eq!(older, vec![993, 994, 995]);
        assert!(!older_more);
        let next = next.expect("page two reports the run");
        assert_eq!(next.runs.len(), 1);
        assert_eq!(next.runs[0].skipped, 4);
        assert_eq!(next.skipped, 4);
        assert_eq!(
            first_skipped + next.skipped,
            4,
            "the run is not counted twice"
        );
    }

    async fn insert_unreadable_copies(pool: &sqlx::SqlitePool, count: u64, newest_ts: i64) {
        use sqlx::Row;

        let sample = sqlx::query(concat!(
            "SELECT thread_id, sender_service_id, sender_device_id, destination_service_id, ",
            "needs_receipt, unidentified_sender, was_plaintext ",
            "FROM thread_messages LIMIT 1",
        ))
        .fetch_one(pool)
        .await
        .expect("a real row to copy");
        let thread_id: i64 = sample.try_get(0).expect("thread");
        let sender: String = sample.try_get(1).expect("sender");
        let device: i64 = sample.try_get(2).expect("device");
        let destination: String = sample.try_get(3).expect("destination");
        let receipt: bool = sample.try_get(4).expect("receipt");
        let unidentified: bool = sample.try_get(5).expect("unidentified");
        let plaintext: bool = sample.try_get(6).expect("plaintext");
        for n in 0..count {
            let ts = newest_ts - i64::try_from(n).expect("n");
            sqlx::query(
                "INSERT INTO thread_messages (
                    ts, thread_id, sender_service_id, sender_device_id, destination_service_id,
                    needs_receipt, unidentified_sender, content_body, was_plaintext
                ) VALUES (?, ?, ?, ?, ?, ?, ?, x'00', ?)",
            )
            .bind(ts)
            .bind(thread_id)
            .bind(&sender)
            .bind(device)
            .bind(&destination)
            .bind(receipt)
            .bind(unidentified)
            .bind(plaintext)
            .execute(pool)
            .await
            .expect("unreadable row");
        }
    }

    /// `bad_count` unreadable rows, newest, then five readable older rows.
    async fn store_with_unreadable_prefix(
        label: &str,
        bad_count: u64,
    ) -> (std::path::PathBuf, String) {
        let dir = temp_session_dir(label);
        let (mut store, url, pool) = open_session_db(&dir).await;
        let contact = kept_contact();
        let thread = Thread::Contact(ServiceId::Aci(contact.uuid.into()));
        store.save_contact(&contact).await.expect("contact");
        for n in 1..=5 {
            store
                .save_message(
                    &thread,
                    envelope_at(contact.uuid, &format!("good-{n}"), 1_600_000_000_000 + n),
                )
                .await
                .expect("good row");
        }
        insert_unreadable_copies(&pool, bad_count, 1_600_000_100_000).await;
        pool.close().await;
        store.close().await.ok();
        (dir, url)
    }

    async fn pages_past_unreadable(url: &str, bad_count: u32) -> (Vec<String>, u32) {
        let store = open_signal_store(url).await.expect("store");
        let contact = kept_contact();
        let thread = Thread::Contact(ServiceId::Aci(contact.uuid.into()));
        let mut before = 1_600_000_100_000 + u64::from(bad_count);
        let mut skipped = 0u32;
        let mut bodies = Vec::new();
        for _ in 0..6 {
            let page = fetch_history_page(&store, url, &thread, before, None)
                .await
                .expect("page");
            bodies.extend(page.rows.iter().filter_map(|content| match &content.body {
                ContentBody::DataMessage(message) => message.body.clone(),
                _ => None,
            }));
            if let Some(cursor) = page.cursor {
                assert!(cursor.before_ms < before);
                skipped = skipped.saturating_add(cursor.skipped);
                if cursor.resume {
                    before = cursor.before_ms;
                }
            }
            if !page.rows.is_empty() {
                assert!(page.more || skipped == bad_count);
                break;
            }
            assert!(page.more, "an empty cap page stays open");
        }
        store.close().await.ok();
        (bodies, skipped)
    }

    #[tokio::test(flavor = "current_thread")]
    async fn the_live_store_pages_past_208_and_300_unreadable_rows() {
        for bad_count in [208u64, 300] {
            let (dir, url) =
                store_with_unreadable_prefix(&format!("live-unreadable-{bad_count}"), bad_count)
                    .await;
            let (bodies, skipped) = pages_past_unreadable(&url, bad_count as u32).await;
            assert_eq!(
                bodies,
                vec!["good-1", "good-2", "good-3", "good-4", "good-5"]
            );
            assert_eq!(skipped, bad_count as u32);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn the_retained_store_pages_past_208_and_300_unreadable_rows() {
        for bad_count in [208u64, 300] {
            let (dir, _) = store_with_unreadable_prefix(
                &format!("retained-unreadable-{bad_count}"),
                bad_count,
            )
            .await;
            let aci = Uuid::from_u128(9);
            let aside = dir.join(RETAINED_DIR).join(aci.to_string());
            std::fs::create_dir_all(&aside).expect("retained dir");
            let from = sqlite_store_path(&dir);
            let to = sqlite_store_path(&aside);
            std::fs::rename(&from, &to).expect("move store");
            std::fs::write(aside.join(RETAINED_SLOT_FILE), "1\n").expect("slot");
            let contact = kept_contact();
            let chat_id = signal_retained_chat_id(1, &contact.uuid.to_string());
            let before_id =
                signal_message_id(1_600_000_100_000 + bad_count, &contact.uuid.to_string());
            let (tx, mut rx) = mpsc::unbounded_channel();
            load_retained_older_page(&dir, &tx, &chat_id, &before_id, None).await;
            drop(tx);
            let first = collect_events(&mut rx).await;
            let cursor = first.iter().find_map(|event| match event {
                AdapterEvent::OlderHistoryLoaded {
                    more: true,
                    store_cursor: Some(cursor),
                    ..
                } if cursor.resume && cursor.skipped == 208 => Some(cursor.clone()),
                _ => None,
            });
            let cursor = cursor.expect("the first retained page resumes");
            assert!(
                first
                    .iter()
                    .all(|event| !matches!(event, AdapterEvent::MessageReceived { .. }))
            );
            let (tx, mut rx) = mpsc::unbounded_channel();
            load_retained_older_page(&dir, &tx, &chat_id, &before_id, Some(cursor.before_ms)).await;
            drop(tx);
            let second = collect_events(&mut rx).await;
            let bodies: Vec<String> = second
                .iter()
                .filter_map(|event| match event {
                    AdapterEvent::MessageReceived { message } => Some(message.body.clone()),
                    _ => None,
                })
                .collect();
            let skipped = second.iter().find_map(|event| match event {
                AdapterEvent::OlderHistoryLoaded { store_cursor, .. } => Some(
                    store_cursor
                        .as_ref()
                        .map(|cursor| cursor.skipped)
                        .unwrap_or(0),
                ),
                _ => None,
            });
            assert_eq!(
                bodies,
                vec!["good-1", "good-2", "good-3", "good-4", "good-5"]
            );
            assert_eq!(208 + skipped.expect("second page"), bad_count as u32);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn a_short_batch_after_skips_does_not_hide_older_rows() {
        let mut seen = HashSet::new();
        let mut page = NewestBound::new(HISTORY_PAGE);
        let mut good = 0usize;
        let first: Vec<u64> = (100..152).collect();
        let fresh = observe_history_rows(&mut seen, &first);
        for (index, ts) in fresh.iter().enumerate() {
            let row = if index < 10 { Err(()) } else { Ok(Some(*ts)) };
            if note_history_row(&mut page, row, u64::MAX, None, |stamp| {
                (*stamp, format!("{stamp}:a"))
            }) {
                good += 1;
            }
        }
        assert_eq!(good, 42);
        assert!(seen.len() < HISTORY_SCAN_CAP);
        let widened = [146, 147, 148, 149, 150, 151, 90, 80];
        let fresh = observe_history_rows(&mut seen, &widened);
        assert_eq!(fresh.len(), 2, "a widened read counts each row once");
        assert!(seen.len() < HISTORY_SCAN_CAP);
        assert!(
            matches!(
                history_read_after(good, widened.len(), seen.len(), false),
                HistoryRead::Widen
            ),
            "a short batch is not the end of the store"
        );
        assert!(
            history_page_more(false, false, false, false),
            "older rows stay reachable"
        );
        assert!(
            !history_page_more(false, true, false, false),
            "a short read ends the page only when the store is exhausted"
        );
        assert!(
            history_page_more(true, true, false, false),
            "a non-empty page at the cap still lets the user page"
        );
        assert!(
            history_page_more(true, true, true, true),
            "an empty page at the cap continues from the store cursor"
        );
        assert!(
            !history_page_more(true, true, true, false),
            "an empty page does not ask again when the cursor cannot move"
        );
    }

    #[test]
    fn a_page_with_one_corrupt_row_returns_the_other_rows() {
        fn push(page: &mut NewestBound<u64>, row: Result<Option<u64>, ()>) {
            note_history_row(page, row, 10_000, None, |ts| (*ts, format!("{ts}:a")));
        }

        let mut page = NewestBound::new(HISTORY_PAGE);
        push(&mut page, Ok(Some(3)));
        push(&mut page, Err(()));
        push(&mut page, Ok(None));
        push(&mut page, Ok(Some(1)));
        push(&mut page, Ok(Some(2)));
        let (rows, _) = page.finish(true);
        assert_eq!(rows, vec![1, 2, 3]);

        let mut bounded = NewestBound::new(HISTORY_PAGE);
        for ts in 1..=(HISTORY_PAGE as u64 + 2) {
            let row = if ts == 4 { Err(()) } else { Ok(Some(ts)) };
            push(&mut bounded, row);
        }
        let (rows, _) = bounded.finish(true);
        assert_eq!(rows.len(), HISTORY_PAGE);
        assert!(!rows.contains(&4));
        assert_eq!(rows.first().copied(), Some(2));
        assert_eq!(rows.last().copied(), Some(HISTORY_PAGE as u64 + 2));
    }

    /// A second `OpenChat` still has the first-page cursor. The map keeps it.
    #[test]
    fn a_second_open_keeps_the_first_page_cursor() {
        let session = Session::new();
        let cursor = thinwire_protocol::HistoryStoreCursor {
            before_ms: 40,
            skipped: 2,
            resume: true,
            runs: vec![thinwire_protocol::HistorySkipRun {
                after_id: Some("9".into()),
                skipped: 2,
            }],
        };
        session.stash_history_resume("chat".into(), cursor.clone());
        assert_eq!(session.history_resume_cursor("chat"), Some(cursor.clone()));
        assert_eq!(session.history_resume_cursor("chat"), Some(cursor));
        assert_eq!(session.history_resume_cursor("other"), None);
    }

    /// Unreadable rows older than the shown page are not counted on this page
    /// when the next read will scan them. The next page counts them once.
    #[test]
    fn a_trailing_skip_is_counted_once_when_the_page_overflows() {
        let mut skips = SkipRuns::new();
        for n in (11..=60).rev() {
            skips.kept(n.to_string());
        }
        skips.skip();
        skips.skip();
        skips.skip();
        for n in (1..=10).rev() {
            skips.kept(n.to_string());
        }
        let shown: Vec<String> = (11..=60).map(|n| n.to_string()).collect();
        let (runs, skipped) = skips.finish(&shown, false);
        assert!(
            runs.is_empty(),
            "an overflow page does not count rows the next read scans"
        );
        assert_eq!(skipped, 0);

        let mut next = SkipRuns::new();
        next.kept("10".into());
        next.skip();
        next.skip();
        next.skip();
        next.kept("1".into());
        let (runs, skipped) = next.finish(&["1".into(), "10".into()], true);
        assert_eq!(skipped, 3, "the next page counts those rows once");
        assert_eq!(runs.len(), 1);
    }

    #[test]
    fn a_history_page_keeps_only_the_newest_messages() {
        let mut page = NewestBound::new(50);
        for n in 1..=60 {
            page.consider(n, n.to_string(), n);
        }
        assert!(page.overflow);
        assert_eq!(page.rows.first().map(|row| row.value), Some(11));
        assert_eq!(page.rows.last().map(|row| row.value), Some(60));
        let mut short = NewestBound::new(50);
        for n in 1..=10 {
            short.consider(n, n.to_string(), n);
        }
        assert!(!short.overflow);
        assert_eq!(short.rows.len(), 10);
    }

    #[test]
    fn a_stored_group_title_stays_on_a_new_message() {
        let sender = Uuid::from_u128(0x3333_3333_3333_3333_3333_3333_3333_3333);
        let key = vec![0x22; 32];
        let content = envelope(
            sender,
            DataMessage {
                body: Some("named group".into()),
                group_v2: Some(GroupContextV2 {
                    master_key: Some(key.clone()),
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
        let id = super::super::group::group_id(&key);
        let mut titles = HashMap::new();
        titles.insert(id.clone(), "Book club".into());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut known = HashSet::new();
        known.insert(id.clone());
        let mut unread = HashMap::new();
        let mut rows = HashMap::new();
        emit_incoming(
            &tx,
            &content,
            &HashMap::new(),
            &titles,
            &mut known,
            &mut unread,
            None,
            &mut rows,
            None,
        );
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        assert!(matches!(
            events.first(),
            Some(AdapterEvent::ConversationUpsert { conversation })
                if conversation.id == id && conversation.title == "Book club"
        ));
    }

    #[test]
    fn two_senders_at_one_millisecond_keep_distinct_ids() {
        let first = Uuid::from_u128(0x1111);
        let second = Uuid::from_u128(0x2222);
        let body = DataMessage {
            body: Some("same time".into()),
            ..Default::default()
        };
        let left = events_for(&envelope(first, body.clone()), &HashMap::new());
        let right = events_for(&envelope(second, body), &HashMap::new());
        let left_id = message_id(&left);
        let right_id = message_id(&right);
        assert_ne!(left_id, right_id);
        assert_eq!(
            thinwire_protocol::signal_store_millis(&left_id),
            thinwire_protocol::signal_store_millis(&right_id)
        );
        assert!(left_id.contains(&first.to_string()));
        assert!(right_id.contains(&second.to_string()));
    }

    #[test]
    fn a_pni_contact_keeps_its_service_id() {
        let uuid = Uuid::from_u128(0x3333_3333_3333_3333_3333_3333_3333_3333);
        let content = Content::from_body(
            DataMessage {
                body: Some("from a phone number".into()),
                ..Default::default()
            },
            Metadata {
                sender: ServiceId::Pni(uuid.into()),
                destination: ServiceId::Aci(Uuid::nil().into()),
                sender_device: DeviceId::new(1).expect("device"),
                pni_verified: None,
                client_timestamp: chrono::DateTime::from_timestamp_millis(1_700_000_000_000)
                    .expect("time"),
                server_timestamp: chrono::DateTime::from_timestamp_millis(1_700_000_000_000)
                    .expect("time"),
                needs_receipt: false,
                unidentified_sender: false,
                was_plaintext: false,
                server_guid: None,
            },
        );
        let events = events_for(&content, &HashMap::new());
        let id = format!("pni:{uuid}");
        assert!(matches!(
            events.first(),
            Some(AdapterEvent::ConversationUpsert { conversation }) if conversation.id == id
        ));
        let parsed = service_id_of(&id).expect("service id");
        assert!(matches!(parsed, ServiceId::Pni(_)));
        assert_eq!(parsed.raw_uuid(), uuid);
    }

    #[test]
    fn an_open_chat_stays_read_and_a_closed_chat_counts() {
        let contact = Uuid::from_u128(0x4444);
        let body = DataMessage {
            body: Some("ping".into()),
            ..Default::default()
        };
        let content = envelope(contact, body);
        let mut unread = HashMap::new();
        let open = events_for_view(
            &content,
            &HashMap::new(),
            Some(&contact.to_string()),
            &mut unread,
        );
        assert!(matches!(
            open.first(),
            Some(AdapterEvent::ConversationUpsert { conversation }) if conversation.unread == 0
        ));
        let mut unread = HashMap::new();
        let first = events_for_view(&content, &HashMap::new(), None, &mut unread);
        let second = events_for_view(&content, &HashMap::new(), None, &mut unread);
        assert!(matches!(
            first.first(),
            Some(AdapterEvent::ConversationUpsert { conversation }) if conversation.unread == 1
        ));
        assert!(matches!(
            second.first(),
            Some(AdapterEvent::ConversationUpsert { conversation }) if conversation.unread == 2
        ));
    }

    #[test]
    fn a_sent_reply_refreshes_the_row() {
        let id = "chat-1".to_string();
        let outbound = Outbound {
            conversation_id: id.clone(),
            body: "sent line".into(),
            request: 7,
            files: Vec::new(),
            reply_to: None,
        };
        let mut names = HashMap::new();
        names.insert(id.clone(), "Ada".into());
        let row = sent_conversation(&outbound, 42, &names, &HashMap::new());
        assert_eq!(row.preview, "sent line");
        assert_eq!(row.title, "Ada");
        assert_eq!(row.unread, 0);
        assert_eq!(row.last_at, 42);
        assert_eq!(row.order, 42);
    }

    /// A photo that the user sends shows in its row at once, over the
    /// caption. Before this change the row had only the text.
    #[test]
    fn a_sent_photo_shows_in_its_row() {
        let outbound = |body: &str, names: &[&str]| Outbound {
            conversation_id: "chat-1".into(),
            body: body.into(),
            request: 7,
            files: names
                .iter()
                .map(|name| thinwire_protocol::OutgoingFile::new((*name).into()).expect("media"))
                .collect(),
            reply_to: None,
        };
        let pointers = |outbound: &Outbound| -> Vec<_> {
            outbound
                .files
                .iter()
                .map(|file| presage::proto::AttachmentPointer {
                    content_type: Some(file.mime().into()),
                    size: Some(1_000),
                    ..Default::default()
                })
                .collect()
        };
        let photo = || Some(thinwire_protocol::photo_resize::photo(4, 2, vec![1, 2, 3]));
        let book = super::super::media::MediaBook::default();

        let captioned = outbound("someone pranked?", &["cat.jpg"]);
        let row = sent_message(&captioned, 1_000, &pointers(&captioned), photo(), &book);
        assert_eq!(row.body, "someone pranked?");
        assert!(row.photo.is_some());
        assert!(row.outbound);
        assert!(book.waiting_chats().is_empty(), "no download");

        let bare = outbound("", &["cat.jpg"]);
        let row = sent_message(&bare, 2_000, &pointers(&bare), photo(), &book);
        assert_eq!(row.body, "", "the photo takes the place of the label");
        assert!(row.photo.is_some());
        let chat = sent_conversation(&bare, 2, &HashMap::new(), &HashMap::new());
        assert_eq!(chat.preview, "[photo]");

        let many = outbound("", &["cat.jpg", "dog.png"]);
        let row = sent_message(&many, 3_000, &pointers(&many), photo(), &book);
        assert_eq!(row.body, "[2 files]");
        assert!(row.photo.is_some());

        // A photo that the app cannot draw keeps the label.
        let row = sent_message(&bare, 4_000, &pointers(&bare), None, &book);
        assert_eq!(row.body, "[photo]");
        assert!(row.photo.is_none());
        assert!(book.waiting_chats().is_empty(), "no download");

        let clip = outbound("look", &["clip.mp4"]);
        let row = sent_message(&clip, 5_000, &pointers(&clip), None, &book);
        assert_eq!(row.body, "look");
        let video = row.video.expect("a video that plays");
        assert!(book.video(video.file_id()).is_some());

        let gif = outbound("", &["cat.gif"]);
        let row = sent_message(&gif, 5_500, &pointers(&gif), None, &book);
        assert_eq!(row.body, "[GIF]");
        assert!(row.video.expect("a GIF that plays").is_gif());

        let text = outbound("hello", &[]);
        let row = sent_message(&text, 6_000, &[], None, &book);
        assert_eq!(row.body, "hello");
        assert!(row.photo.is_none() && row.video.is_none());
    }

    #[test]
    fn an_unnamed_contact_does_not_use_its_id_as_the_title() {
        assert_eq!(visible_title("", "abcd-ef"), "Signal user abcd");
        assert_eq!(visible_title("Ada", "abcd-ef"), "Ada");
    }

    #[test]
    fn the_first_history_page_uses_the_current_time() {
        let now = 1_700_000_000_000;
        let before = initial_history_before(now);
        assert_eq!(before, now + 1);
        let (start, reached_start) = history_window(before, HISTORY_WINDOW_MS);
        assert!(!reached_start);
        assert_eq!(start, before - HISTORY_WINDOW_MS);
        assert!(now >= start && now < before);
        let older_than_the_window = now - HISTORY_WINDOW_MS - 1;
        assert!(older_than_the_window < start);
        let wider = widen_history_span(before, HISTORY_WINDOW_MS);
        let (wider_start, wider_reached) = history_window(before, wider);
        assert!(!wider_reached);
        assert!(wider_start > 0);
        assert!(wider_start < start);
    }

    #[test]
    fn a_history_window_stays_bounded_until_the_page_fills() {
        let before = 10 * HISTORY_WINDOW_MS;
        let (start, reached) = history_window(before, HISTORY_WINDOW_MS);
        assert_eq!(start, before - HISTORY_WINDOW_MS);
        assert!(!reached);
        assert!(!window_is_enough(3, HISTORY_PAGE, false));
        assert!(window_is_enough(HISTORY_PAGE, HISTORY_PAGE, false));
        assert!(window_is_enough(1, HISTORY_PAGE, true));
        let wider = widen_history_span(before, HISTORY_WINDOW_MS);
        assert!(wider > HISTORY_WINDOW_MS);
        assert!(wider < before);
    }

    #[test]
    fn messages_that_share_the_boundary_millisecond_stay_reachable() {
        use std::ops::RangeBounds;

        let rows: Vec<(u64, String)> = (0..120)
            .map(|index| (5_000, format!("5000:s{index:03}")))
            .collect();
        assert!(!history_bounds(0, 5_001, false).contains(&5_001));
        assert!(history_bounds(0, 5_000, true).contains(&5_000));
        assert!(!history_bounds(0, 5_000, true).contains(&5_001));

        let mut before = 5_001;
        let mut before_id = None;
        let mut seen = Vec::new();
        for _ in 0..5 {
            let (page, high_water) = select_history_ids(&rows, before, before_id.as_deref());
            assert!(high_water <= HISTORY_PAGE);
            assert!(!page.is_empty());
            for id in &page {
                assert!(!seen.contains(id), "{id} returned twice");
            }
            let oldest = page.first().expect("oldest").clone();
            before = thinwire_protocol::signal_store_millis(&oldest).expect("cursor millis");
            before_id = Some(oldest);
            seen.extend(page);
            if seen.len() == rows.len() {
                break;
            }
        }
        let mut expected: Vec<String> = rows.into_iter().map(|(_, id)| id).collect();
        expected.sort();
        let mut got = seen;
        got.sort();
        assert_eq!(got, expected);
        assert_eq!(before_id.as_deref(), Some("5000:s000"));
    }

    #[test]
    fn a_history_read_keeps_at_most_one_page_of_rows() {
        let mut page = NewestBound::new(HISTORY_PAGE);
        let mut high_water = 0;
        for index in 0..10_000u64 {
            let id = format!("{index}:sender");
            page.consider(index, id, ());
            high_water = high_water.max(page.rows.len());
        }
        assert!(high_water <= HISTORY_PAGE);
        assert_eq!(page.rows.len(), HISTORY_PAGE);
        assert!(page.overflow);
        assert_eq!(
            page.rows.first().expect("oldest").millis,
            10_000 - HISTORY_PAGE as u64
        );
        assert_eq!(page.rows.last().expect("newest").millis, 9_999);

        let mut burst = NewestBound::new(HISTORY_PAGE);
        let mut burst_high = 0;
        for index in 0..5_000 {
            let id = format!("8000:s{index:04}");
            if is_on_history_page(8_000, &id, 8_001, None) {
                burst.consider(8_000, id, ());
            }
            burst_high = burst_high.max(burst.rows.len());
        }
        assert!(burst_high <= HISTORY_PAGE);
        assert_eq!(burst.rows.len(), HISTORY_PAGE);
        assert_eq!(
            burst.rows.first().expect("oldest peer").id,
            format!("8000:s{:04}", 5_000 - HISTORY_PAGE)
        );
    }

    /// #175: a window with more rows than one page still returns a bounded read.
    #[tokio::test]
    async fn a_history_page_reads_a_bounded_number_of_rows() {
        let path = std::env::temp_dir().join(format!(
            "thinwire-signal-history-{}.sqlite",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let url = path.to_str().expect("temp path");
        let options = url
            .parse::<sqlx::sqlite::SqliteConnectOptions>()
            .expect("url")
            .create_if_missing(true);
        let pool = sqlx::SqlitePool::connect_with(options).await.expect("db");
        sqlx::query(
            "CREATE TABLE threads (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                group_master_key BLOB UNIQUE,
                recipient_id BLOB
            )",
        )
        .execute(&pool)
        .await
        .expect("threads");
        sqlx::query(
            "CREATE TABLE thread_messages (
                ts INTEGER NOT NULL,
                thread_id INTEGER NOT NULL,
                PRIMARY KEY (ts, thread_id)
            )",
        )
        .execute(&pool)
        .await
        .expect("messages");
        let key = [9u8; 32];
        sqlx::query("INSERT INTO threads (group_master_key) VALUES (?)")
            .bind(key.as_slice())
            .execute(&pool)
            .await
            .expect("thread");
        let thread_id: i64 =
            sqlx::query_scalar("SELECT id FROM threads WHERE group_master_key = ?")
                .bind(key.as_slice())
                .fetch_one(&pool)
                .await
                .expect("thread id");
        let stored = 200i64;
        for ts in 1..=stored {
            sqlx::query("INSERT INTO thread_messages (ts, thread_id) VALUES (?, ?)")
                .bind(ts)
                .bind(thread_id)
                .execute(&pool)
                .await
                .expect("row");
        }
        let thread = Thread::Group(key);
        let got = super::read_history_timestamps(
            &pool,
            &thread,
            0,
            u64::try_from(stored).expect("end") + 1,
            false,
            HISTORY_READ_LIMIT,
        )
        .await
        .expect("bounded read");
        pool.close().await;
        let _ = std::fs::remove_file(&path);
        assert!(
            got.len() <= HISTORY_READ_LIMIT,
            "the read stays within the limit"
        );
        assert!(
            got.len() < stored as usize,
            "the window holds more than one page"
        );
        assert_eq!(got.len(), HISTORY_READ_LIMIT);
        assert_eq!(got.first().copied(), Some(stored as u64));
        assert_eq!(
            got.last().copied(),
            Some(stored as u64 - HISTORY_READ_LIMIT as u64 + 1)
        );
    }

    fn select_history_ids(
        rows: &[(u64, String)],
        before: u64,
        before_id: Option<&str>,
    ) -> (Vec<String>, usize) {
        let mut page = NewestBound::new(HISTORY_PAGE);
        let mut high_water = 0;
        for (millis, id) in rows {
            if is_on_history_page(*millis, id, before, before_id) {
                page.consider(*millis, id.clone(), id.clone());
            }
            high_water = high_water.max(page.rows.len());
        }
        let ids = page.rows.iter().map(|row| row.id.clone()).collect();
        (ids, high_water)
    }

    #[test]
    fn a_failed_history_read_stays_retryable() {
        let (page, more, note, cursor) = older_page_outcome(None);
        assert!(page.is_empty());
        assert!(more);
        assert_eq!(note, Some(HISTORY_READ_FAILED));
        assert!(cursor.is_none());
        let (page, more, note, cursor) = older_page_outcome(Some(HistoryPage::empty()));
        assert!(page.is_empty());
        assert!(!more);
        assert!(note.is_none());
        assert!(cursor.is_none());
    }

    #[test]
    fn a_live_sender_is_another_person_with_the_message_key() {
        let person = Uuid::from_u128(0x7777);
        let own = Uuid::from_u128(0x8888);
        let keyed = envelope(
            person,
            DataMessage {
                body: Some("hi".into()),
                profile_key: Some(vec![3; 32]),
                ..Default::default()
            },
        );
        let (uuid, key) = live_sender(&keyed, &own.to_string()).expect("sender");
        assert_eq!(uuid, person);
        assert_eq!(key.map(|key| key.bytes), Some([3; 32]));
        let unkeyed = envelope(person, DataMessage::default());
        assert!(
            live_sender(&unkeyed, &own.to_string())
                .expect("sender")
                .1
                .is_none()
        );
        let mine = envelope(own, DataMessage::default());
        assert!(
            live_sender(&mine, &own.to_string()).is_none(),
            "an own message"
        );
    }

    #[test]
    fn a_found_name_renames_a_one_to_one_row() {
        let id = Uuid::from_u128(0x9999).to_string();
        let mut group = inbox_row("signal:group:abc", 0);
        group.is_group = true;
        let rows = HashMap::from([(id.clone(), inbox_row(&id, 0)), (group.id.clone(), group)]);
        let names = HashMap::from([
            (id.clone(), "Ada".to_string()),
            ("signal:group:abc".to_string(), "Bea".to_string()),
        ]);
        let renamed = renamed_rows(&rows, &names);
        assert_eq!(renamed.len(), 1);
        assert_eq!(renamed[0].id, id);
        assert_eq!(renamed[0].title, "Ada");
        let rows = HashMap::from([(id.clone(), renamed[0].clone())]);
        assert!(renamed_rows(&rows, &names).is_empty(), "no change, no row");
    }

    #[test]
    fn a_refresh_keeps_the_worker_unread_count() {
        let contact = Uuid::from_u128(0x5555);
        let id = contact.to_string();
        let mut unread = HashMap::new();
        unread.insert(id.clone(), 4);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut rows = HashMap::new();
        emit_refreshed_row(&tx, &mut rows, &unread, inbox_row(&id, 0));
        let content = envelope(
            contact,
            DataMessage {
                body: Some("stored line".into()),
                ..Default::default()
            },
        );
        emit_content(
            &tx,
            &content,
            &HashMap::new(),
            &HashMap::new(),
            &mut rows,
            Some(&unread),
            None,
        );
        let mut counts = Vec::new();
        while let Ok(event) = rx.try_recv() {
            if let AdapterEvent::ConversationUpsert { conversation } = event {
                assert_eq!(conversation.id, id);
                counts.push(conversation.unread);
            }
        }
        assert_eq!(counts, vec![4, 4]);
        assert_eq!(rows.get(&id).expect("row").unread, 4);
    }

    /// The photos of a chat that is not open wait, until the app turns the
    /// automatic download on.
    #[test]
    fn the_auto_download_choice_starts_off_and_follows_the_app() {
        let session = Session::new();
        assert!(!session.auto_download());
        session.set_auto_download(true);
        assert!(session.auto_download());
        session.set_auto_download(false);
        assert!(!session.auto_download());
        let src = include_str!("live.rs");
        let receive = &src[src
            .find("// A photo of the open chat downloads now.")
            .expect("hook")..];
        let receive = &receive[..600];
        assert!(receive.contains("session.auto_download()"));
        assert!(receive.contains("session.media().waiting_chats()"));
    }

    /// "Mark as read" queues its own job: it clears the count of that
    /// chat, and the viewed chat does not change.
    #[test]
    fn a_mark_read_job_clears_its_chat_and_keeps_the_viewed_chat() {
        let session = Session::new();
        let mut jobs = session.install_jobs_for_test();
        session.set_viewed(Some("b".to_string()));
        assert!(session.request_mark_read("a".to_string()));
        let Ok(WorkerJob::MarkRead(id)) = jobs.try_recv() else {
            panic!("the job carries the chat");
        };
        assert_eq!(id, "a");
        assert_eq!(session.viewed().as_deref(), Some("b"));
        let mut unread = HashMap::from([("a".to_string(), 3)]);
        let mut rows = HashMap::from([("a".to_string(), inbox_row("a", 3))]);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        clear_viewed(&tx, &mut unread, &mut rows, Some(id));
        assert_eq!(unread.get("a"), Some(&0));
        let Ok(AdapterEvent::ConversationUpsert { conversation }) = rx.try_recv() else {
            panic!("the row goes out again");
        };
        assert_eq!(conversation.unread, 0);
    }

    #[test]
    fn two_queued_viewed_jobs_clear_their_own_chats() {
        let session = Session::new();
        let mut jobs = session.install_jobs_for_test();
        session.set_viewed(Some("b".to_string()));
        assert!(session.request_viewed(Some("a".to_string())));
        assert!(session.request_viewed(Some("b".to_string())));
        assert_eq!(session.viewed().as_deref(), Some("b"));

        let mut unread = HashMap::from([("a".to_string(), 2), ("b".to_string(), 5)]);
        let mut rows = HashMap::from([
            ("a".to_string(), inbox_row("a", 2)),
            ("b".to_string(), inbox_row("b", 5)),
        ]);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut queued = Vec::new();
        for _ in 0..2 {
            let Ok(WorkerJob::Viewed(id)) = jobs.try_recv() else {
                panic!("queued job must carry the viewed chat");
            };
            queued.push(id);
        }
        assert!(jobs.try_recv().is_err());
        assert_eq!(queued, vec![Some("a".to_string()), Some("b".to_string())]);
        for id in queued {
            clear_viewed(&tx, &mut unread, &mut rows, id);
        }
        assert_eq!(unread.get("a"), Some(&0));
        assert_eq!(unread.get("b"), Some(&0));
        assert_eq!(rows.get("a").expect("a").unread, 0);
        assert_eq!(rows.get("b").expect("b").unread, 0);
        let mut cleared = Vec::new();
        while let Ok(event) = rx.try_recv() {
            if let AdapterEvent::ConversationUpsert { conversation } = event {
                cleared.push((conversation.id, conversation.unread));
            }
        }
        assert_eq!(cleared, vec![("a".to_string(), 0), ("b".to_string(), 0)]);
    }

    fn inbox_row(id: &str, unread: u32) -> Conversation {
        Conversation {
            protocol: ProtocolId::Signal,
            id: id.to_string(),
            title: id.to_string(),
            participant: id.to_string(),
            preview: String::new(),
            unread,
            order: 0,
            last_at: 0,
            is_group: false,
            writable: true,
            muted: false,
            placeholder: false,
            has_topics: false,
            avatar: Default::default(),
            mentions_notify: false,
        }
    }

    fn message_id(events: &[AdapterEvent]) -> String {
        events
            .iter()
            .find_map(|event| match event {
                AdapterEvent::MessageReceived { message } => Some(message.id.clone()),
                _ => None,
            })
            .expect("message")
    }

    const PERSON_PNG: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90,
        0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x38,
        0xA1, 0xA1, 0x01, 0x00, 0x02, 0xD4, 0x01, 0x19, 0x05, 0x50, 0x8F, 0xA4, 0x00, 0x00, 0x00,
        0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];

    const GROUP_PNG: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90,
        0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0xD0,
        0x08, 0x38, 0x01, 0x00, 0x01, 0xE4, 0x01, 0x41, 0x18, 0x82, 0xF0, 0xA7, 0x00, 0x00, 0x00,
        0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];

    fn pictured_group(title: &str, avatar: &str) -> Group {
        Group {
            title: title.to_string(),
            avatar: avatar.to_string(),
            disappearing_messages_timer: None,
            access_control: None,
            revision: 3,
            members: Vec::new(),
            pending_members: Vec::new(),
            requesting_members: Vec::new(),
            invite_link_password: Vec::new(),
            description: None,
        }
    }

    #[tokio::test]
    async fn a_contact_with_no_name_gets_its_profile_name_or_phone() {
        use presage::libsignal_service::Profile;
        use presage::libsignal_service::prelude::phonenumber;
        use presage::libsignal_service::profile_name::ProfileName;
        use presage::libsignal_service::zkgroup::profiles::ProfileKey;

        let dir = temp_session_dir("person-names");
        let (mut store, _, _pool) = open_session_db(&dir).await;
        let named = named_contact(0x1111, "Ada");
        let profiled = named_contact(0x2222, "");
        let mut keyed_only = named_contact(0x3333, "");
        keyed_only.profile_key.clear();
        let mut phoned = named_contact(0x4444, "");
        phoned.profile_key.clear();
        phoned.phone_number = Some(phonenumber::parse(None, "+4915112345678").expect("phone"));
        let mut unknown = named_contact(0x5555, "");
        unknown.profile_key.clear();
        let mut unfetched = named_contact(0x6666, "");
        unfetched.profile_key = vec![6; 32];
        for contact in [
            &named,
            &profiled,
            &keyed_only,
            &phoned,
            &unknown,
            &unfetched,
        ] {
            store.save_contact(contact).await.expect("contact");
        }
        let profile = |given: &str, family: Option<&str>| Profile {
            name: Some(ProfileName {
                given_name: given.to_string(),
                family_name: family.map(str::to_string),
            }),
            about: None,
            about_emoji: None,
            avatar: None,
            unrestricted_unidentified_access: false,
        };
        store
            .save_profile(
                profiled.uuid,
                ProfileKey::create([1; 32]),
                profile("Bea", Some("Lima")),
                chrono::Utc::now(),
            )
            .await
            .expect("profile");
        // A key that presage stored from a message, not on the contact.
        store
            .save_profile(
                keyed_only.uuid,
                ProfileKey::create([3; 32]),
                profile("Cid", None),
                chrono::Utc::now(),
            )
            .await
            .expect("message key profile");

        let names = person_names(&store).await;
        let title = |contact: &Contact| conversation_from_contact(contact, &names).title;
        assert_eq!(title(&named), "Ada");
        assert_eq!(title(&profiled), "Bea Lima");
        assert_eq!(title(&keyed_only), "Cid");
        assert_eq!(title(&phoned), "+4915112345678");
        assert_eq!(title(&unknown), "Signal user 0000");
        for contact in [&named, &profiled, &keyed_only, &phoned, &unknown] {
            assert!(
                !title(contact).contains(&contact.uuid.to_string()),
                "the raw id never shows"
            );
        }
        assert_eq!(
            super::super::group::sender_name(&profiled.uuid.to_string(), &names),
            "Bea Lima",
            "a group sender uses the same name"
        );

        let plan = profile_name_plan(&store).await;
        let planned: Vec<Uuid> = plan.iter().map(|(uuid, _)| *uuid).collect();
        assert_eq!(
            planned,
            vec![unfetched.uuid],
            "only a nameless contact with a key and no stored profile is fetched"
        );
        assert_eq!(plan[0].1, [6; 32]);
    }

    /// A shown chat waits for a lookup one time for each link. The first
    /// chats of the list do not ask twice.
    #[test]
    fn a_shown_chat_waits_one_time_for_each_link() {
        let session = Session::new();
        session.chat_shown("a".into());
        let mut jobs = session.install_jobs_for_test();
        assert!(session.pictures().claim("first"));
        session.chat_shown("b".into());
        session.chat_shown("b".into());
        session.chat_shown("first".into());
        let mut queued = 0;
        while let Ok(job) = jobs.try_recv() {
            assert!(matches!(job, WorkerJob::Pictures));
            queued += 1;
        }
        assert_eq!(queued, 2);
        assert_eq!(session.pictures().take_waiting(), ["a", "b"]);
        assert!(session.pictures().take_waiting().is_empty());
        session.pictures().new_link();
        let mut again = session.pictures().take_waiting();
        again.sort();
        assert_eq!(again, ["a", "b", "first"]);
    }

    /// A shown chat gets a plan with no limit on its place in the list.
    #[tokio::test]
    async fn a_shown_person_and_group_get_a_picture_plan() {
        let dir = temp_session_dir("shown-avatars");
        let (mut store, _, _) = open_session_db(&dir).await;
        let keyed = named_contact(0x3333, "Keyed");
        let other = named_contact(0x4444, "Not shown");
        store.save_contact(&keyed).await.expect("keyed");
        store.save_contact(&other).await.expect("other");
        let key = [0x22; 32];
        store
            .save_group(key, pictured_group("Remote", "cdn/remote"))
            .await
            .expect("group");
        let session = Session::new();
        let group = session.groups.lock().await.remember(&key);
        let shown = vec![keyed.uuid.to_string(), group, "group:none".into()];
        let plan = shown_avatar_plan(&store, &session, shown).await;
        assert!(plan.ready.is_empty());
        let people: Vec<Uuid> = plan.profiles.iter().map(|(id, _)| *id).collect();
        assert_eq!(people, [keyed.uuid]);
        assert_eq!(plan.groups.len(), 1);
        assert_eq!(plan.groups[0].key, key);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_person_and_a_group_with_a_picture_show_it() {
        let dir = temp_session_dir("avatars");
        let (mut store, _, pool) = open_session_db(&dir).await;
        let mut person = named_contact(0x1111, "Karthikeya Udupa");
        person.profile_key.clear();
        let mut blank = named_contact(0x2222, "No Photo");
        blank.profile_key.clear();
        let keyed = named_contact(0x3333, "Keyed");
        store.save_contact(&person).await.expect("person");
        store.save_contact(&blank).await.expect("blank");
        store.save_contact(&keyed).await.expect("keyed");
        sqlx::query("UPDATE contacts SET avatar = ? WHERE uuid = ?")
            .bind(PERSON_PNG)
            .bind(person.uuid.as_bytes().as_slice())
            .execute(&pool)
            .await
            .expect("person picture");

        let cached_key = [0x11; 32];
        let remote_key = [0x22; 32];
        let empty_key = [0x33; 32];
        let cached = pictured_group("KFTC forever", "cdn/group");
        store
            .save_group(cached_key, pictured_group("KFTC forever", "cdn/group"))
            .await
            .expect("cached group");
        let group_png = GROUP_PNG.to_vec();
        store
            .save_group_avatar(cached_key, "cdn/group", &group_png)
            .await
            .expect("group picture");
        store
            .save_group(remote_key, pictured_group("Remote", "cdn/remote"))
            .await
            .expect("remote group");
        store
            .save_group(empty_key, pictured_group("Plain", ""))
            .await
            .expect("plain group");

        let plan = avatar_plan(&store).await;
        let person_id = person.uuid.to_string();
        let blank_id = blank.uuid.to_string();
        let group_id = super::super::group::group_id(&cached_key);
        let person_bytes = plan
            .ready
            .iter()
            .find(|(id, _)| id == &person_id)
            .map(|(_, bytes)| bytes.clone());
        let group_bytes = plan
            .ready
            .iter()
            .find(|(id, _)| id == &group_id)
            .map(|(_, bytes)| bytes.clone());
        assert!(
            person_bytes.is_some(),
            "a contact with a stored picture is pictured"
        );
        assert!(
            group_bytes.is_some(),
            "a group with a stored picture is pictured"
        );
        assert!(
            plan.ready.iter().all(|(id, _)| id != &blank_id),
            "a contact with no picture is not pictured"
        );
        assert!(
            plan.profiles.iter().any(|(id, _)| *id == keyed.uuid),
            "a contact with a profile key and no picture is fetched"
        );
        assert!(
            plan.profiles.iter().all(|(id, _)| *id != blank.uuid),
            "a contact with no key and no picture is not fetched"
        );
        assert!(
            plan.groups.iter().any(|group| group.key == remote_key),
            "a group that names a picture is fetched"
        );
        assert!(
            plan.groups.iter().all(|group| group.key != empty_key),
            "a group with no picture is not fetched"
        );
        assert!(
            plan.groups.iter().all(|group| group.key != cached_key),
            "a cached group picture is not downloaded again"
        );

        let mut rows = [
            conversation_from_contact(&person, &HashMap::new()),
            conversation_from_contact(&blank, &HashMap::new()),
            conversation_from_group(&cached_key, &cached),
        ];
        for (id, bytes) in [
            (person_id.clone(), person_bytes),
            (group_id.clone(), group_bytes),
        ] {
            let raw = bytes.expect("picture");
            let small = thinwire_protocol::photo_resize::avatar_from_bytes(&raw).expect("jpeg");
            let row = rows.iter_mut().find(|row| row.id == id).expect("row");
            row.avatar.bytes = Some(thinwire_protocol::ImageBytes::new(small));
        }
        let person_row = rows.iter().find(|row| row.id == person_id).expect("person");
        let group_row = rows.iter().find(|row| row.id == group_id).expect("group");
        let blank_row = rows.iter().find(|row| row.id == blank_id).expect("blank");
        assert!(person_row.avatar.ready(), "the person shows the picture");
        assert!(group_row.avatar.ready(), "the group shows the picture");
        assert_ne!(
            person_row.avatar.bytes, group_row.avatar.bytes,
            "the person and the group keep their own pictures"
        );
        assert!(
            !blank_row.avatar.ready(),
            "a contact with no picture stays on initials"
        );

        pool.close().await;
        store.close().await.ok();
        let _ = std::fs::remove_dir_all(&dir);
    }
    // region: disappearing messages and deleted chats

    /// A store in a new temp file, with the contact Ada (uuid 9).
    async fn store_with_ada(name: &str) -> (SqliteStore, String, std::path::PathBuf) {
        let path = std::env::temp_dir().join(format!(
            "thinwire-signal-{name}-{}.sqlite",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let url = path.to_str().expect("temp path").to_string();
        let store = open_signal_store(&url).await.expect("store");
        let pool = open_test_pool(&url).await;
        sqlx::query(KEPT_CONTACT)
            .bind(Uuid::from_u128(9).as_bytes().as_slice())
            .bind([9u8; 32].as_slice())
            .execute(&pool)
            .await
            .expect("contact");
        pool.close().await;
        (store, url, path)
    }

    fn ada_row(chat: &str, preview: &str) -> Conversation {
        Conversation {
            protocol: ProtocolId::Signal,
            id: chat.to_string(),
            title: "Ada".into(),
            participant: chat.to_string(),
            preview: preview.into(),
            unread: 0,
            order: 3,
            last_at: 3,
            is_group: false,
            writable: true,
            muted: false,
            placeholder: false,
            has_topics: false,
            avatar: Default::default(),
            mentions_notify: false,
        }
    }

    const OWN: Own<'static> = Own {
        aci: "own",
        number: "",
    };

    fn ada_thread() -> Thread {
        Thread::Contact(ServiceId::Aci(Uuid::from_u128(9).into()))
    }

    fn timed_envelope(millis: i64, seconds: Option<u32>) -> Content {
        let mut content = envelope_at(Uuid::from_u128(9), "hello", millis);
        if let ContentBody::DataMessage(data) = &mut content.body {
            data.expire_timer = seconds;
        }
        content
    }

    fn sync_envelope(
        delete: presage::libsignal_service::proto::sync_message::DeleteForMe,
    ) -> Content {
        use presage::libsignal_service::proto::SyncMessage;
        use presage::libsignal_service::proto::sync_message::Content as SyncContent;
        let mut content = envelope_at(Uuid::nil(), "", 50_000);
        content.body = ContentBody::SynchronizeMessage(SyncMessage {
            content: Some(SyncContent::DeleteForMe(delete)),
            ..Default::default()
        });
        content
    }

    fn ada_identifier() -> presage::libsignal_service::proto::ConversationIdentifier {
        use presage::libsignal_service::proto::conversation_identifier::Identifier;
        presage::libsignal_service::proto::ConversationIdentifier {
            identifier: Some(Identifier::ThreadServiceId(Uuid::from_u128(9).to_string())),
        }
    }

    async fn stored_times(store: &SqliteStore, thread: &Thread) -> Vec<u64> {
        store
            .messages(thread, ..)
            .await
            .expect("messages")
            .flatten()
            .map(|content| content_millis(&content))
            .collect()
    }

    fn ada_message(millis: u64) -> presage::libsignal_service::proto::AddressableMessage {
        use presage::libsignal_service::proto::addressable_message::Author;
        presage::libsignal_service::proto::AddressableMessage {
            author: Some(Author::AuthorServiceId(Uuid::from_u128(9).to_string())),
            sent_timestamp: Some(millis),
        }
    }

    fn removed_ids(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<AdapterEvent>,
    ) -> Vec<Vec<String>> {
        std::iter::from_fn(|| rx.try_recv().ok())
            .filter_map(|event| match event {
                AdapterEvent::MessagesRemoved { message_ids, .. } => Some(message_ids),
                _ => None,
            })
            .collect()
    }

    /// The phone deleted the chat. Its messages leave the store, the row
    /// leaves the list, and the next chat list keeps it out, also after a
    /// restart. A newer message brings the chat back.
    #[tokio::test]
    async fn a_chat_deleted_on_the_phone_stays_out_of_the_list() {
        use presage::libsignal_service::proto::sync_message::DeleteForMe;
        use presage::libsignal_service::proto::sync_message::delete_for_me::ConversationDelete;
        let (store, url, path) = store_with_ada("chat-delete").await;
        let thread = ada_thread();
        for millis in [1_000, 2_000] {
            store
                .save_message(&thread, envelope_at(Uuid::from_u128(9), "old", millis))
                .await
                .expect("history");
        }
        let delete = sync_envelope(DeleteForMe {
            conversation_deletes: vec![ConversationDelete {
                conversation: Some(ada_identifier()),
                most_recent_messages: vec![ada_message(2_000)],
                is_full_delete: Some(true),
                ..Default::default()
            }],
            ..Default::default()
        });
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut marks = super::super::chat_delete::DeletedChats::default();
        let outcome = apply_delete_for_me(&store, &tx, &delete, &mut marks, OWN, 60_000).await;
        let chat = Uuid::from_u128(9).to_string();
        assert_eq!(outcome.chats, vec![chat.clone()]);
        assert!(outcome.marks_changed);
        assert!(matches!(
            rx.try_recv(),
            Ok(AdapterEvent::ConversationRemoved { id, .. }) if id == chat
        ));
        assert!(stored_times(&store, &thread).await.is_empty());
        // The mark survives a restart of the helper.
        write_deleted_chats(&url, &marks).await;
        let mut marks = read_deleted_chats(&url).await;
        assert!(marks.is_deleted(&chat));
        assert!(!keep_deleted_chat(&store, &tx, &mut marks, &chat, &thread).await);
        assert!(matches!(
            rx.try_recv(),
            Ok(AdapterEvent::ConversationRemoved { .. })
        ));
        store
            .save_message(&thread, envelope_at(Uuid::from_u128(9), "new", 4_000))
            .await
            .expect("new message");
        assert!(keep_deleted_chat(&store, &tx, &mut marks, &chat, &thread).await);
        assert!(!marks.is_deleted(&chat), "the newer message ends the mark");
        store.close().await.ok();
        let _ = std::fs::remove_file(&path);
    }

    /// A message newer than the delete stays, and so does the row. A
    /// local-only delete of a chat with messages changes nothing.
    #[tokio::test]
    async fn a_chat_with_a_newer_message_keeps_its_row() {
        use presage::libsignal_service::proto::sync_message::DeleteForMe;
        use presage::libsignal_service::proto::sync_message::delete_for_me::{
            ConversationDelete, LocalOnlyConversationDelete,
        };
        let (store, _url, path) = store_with_ada("chat-delete-newer").await;
        let thread = ada_thread();
        for millis in [1_000, 2_000, 3_000] {
            store
                .save_message(&thread, envelope_at(Uuid::from_u128(9), "old", millis))
                .await
                .expect("history");
        }
        let delete = sync_envelope(DeleteForMe {
            conversation_deletes: vec![ConversationDelete {
                conversation: Some(ada_identifier()),
                most_recent_messages: vec![ada_message(2_000)],
                is_full_delete: Some(true),
                ..Default::default()
            }],
            local_only_conversation_deletes: vec![LocalOnlyConversationDelete {
                conversation: Some(ada_identifier()),
            }],
            ..Default::default()
        });
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut marks = super::super::chat_delete::DeletedChats::default();
        let outcome = apply_delete_for_me(&store, &tx, &delete, &mut marks, OWN, 60_000).await;
        let chat = Uuid::from_u128(9).to_string();
        assert!(outcome.chats.is_empty(), "the row stays");
        assert!(!outcome.marks_changed);
        assert_eq!(outcome.removed.len(), 1);
        assert_eq!(
            removed_ids(&mut rx),
            vec![vec![
                signal_message_id(2_000, &chat),
                signal_message_id(1_000, &chat)
            ]]
        );
        assert_eq!(stored_times(&store, &thread).await, vec![3_000]);
        store.close().await.ok();
        let _ = std::fs::remove_file(&path);
    }

    /// A clear of the chat (no full delete) removes the messages and keeps
    /// the row. A delete of one message on the phone removes its row here.
    /// An own message has the id of a send of this run too.
    #[tokio::test]
    async fn a_cleared_chat_and_a_deleted_message_leave_the_window() {
        use presage::libsignal_service::proto::sync_message::DeleteForMe;
        use presage::libsignal_service::proto::sync_message::delete_for_me::{
            ConversationDelete, MessageDeletes,
        };
        let (store, _url, path) = store_with_ada("chat-clear").await;
        let thread = ada_thread();
        store
            .save_message(&thread, envelope_at(Uuid::from_u128(9), "old", 1_000))
            .await
            .expect("history");
        let delete = sync_envelope(DeleteForMe {
            message_deletes: vec![MessageDeletes {
                conversation: Some(ada_identifier()),
                messages: vec![ada_message(500)],
            }],
            conversation_deletes: vec![ConversationDelete {
                conversation: Some(ada_identifier()),
                most_recent_messages: vec![ada_message(1_000)],
                is_full_delete: Some(false),
                ..Default::default()
            }],
            ..Default::default()
        });
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut marks = super::super::chat_delete::DeletedChats::default();
        let chat = Uuid::from_u128(9).to_string();
        // Ada is "own" here, so each id has its "me" form too.
        let own = Own {
            aci: &chat,
            number: "",
        };
        let outcome = apply_delete_for_me(&store, &tx, &delete, &mut marks, own, 60_000).await;
        assert!(outcome.chats.is_empty(), "the row stays");
        assert!(!outcome.marks_changed);
        assert_eq!(
            removed_ids(&mut rx),
            vec![
                vec![signal_message_id(500, &chat), signal_message_id(500, "me")],
                vec![
                    signal_message_id(1_000, &chat),
                    signal_message_id(1_000, "me")
                ]
            ]
        );
        assert!(stored_times(&store, &thread).await.is_empty());
        store.close().await.ok();
        let _ = std::fs::remove_file(&path);
    }

    /// A delete for everyone takes an unread message out of the count, and
    /// the row shows the newest message that stays.
    #[tokio::test]
    async fn a_message_deleted_for_everyone_leaves_the_count_and_the_preview() {
        let (store, _url, path) = store_with_ada("remote-delete").await;
        let thread = ada_thread();
        store
            .save_message(&thread, envelope_at(Uuid::from_u128(9), "first", 1_000))
            .await
            .expect("history");
        let chat = Uuid::from_u128(9).to_string();
        let mut read_book = super::super::read_sync::ReadBook::default();
        read_book.note(&chat, &chat, 2_000);
        let mut unread = HashMap::from([(chat.clone(), 1)]);
        let mut rows = HashMap::from([(
            chat.clone(),
            Conversation {
                unread: 1,
                ..ada_row(&chat, "second")
            },
        )]);
        let mut remove = envelope_at(Uuid::from_u128(9), "", 3_000);
        if let ContentBody::DataMessage(data) = &mut remove.body {
            data.body = None;
            data.delete = Some(presage::libsignal_service::proto::data_message::Delete {
                target_sent_timestamp: Some(2_000),
            });
        }
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let removed = emit_remote_delete(&tx, &remove, "own").expect("a delete");
        after_removed(
            &store,
            &tx,
            &removed,
            &mut read_book,
            &HashMap::new(),
            &HashMap::new(),
            &mut rows,
            &mut unread,
        )
        .await;
        let events: Vec<AdapterEvent> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert!(matches!(
            &events[0],
            AdapterEvent::MessagesRemoved { message_ids, .. }
                if *message_ids == vec![signal_message_id(2_000, &chat)]
        ));
        assert_eq!(unread[&chat], 0);
        assert_eq!(rows[&chat].unread, 0);
        assert_eq!(rows[&chat].preview, "first");
        store.close().await.ok();
        let _ = std::fs::remove_file(&path);
    }

    /// A message whose timer ended while the app was closed leaves the store
    /// at the link. The other one leaves the store and the window when its
    /// timer ends. A message with no timer stays.
    #[tokio::test]
    async fn a_disappearing_message_leaves_when_its_timer_ends() {
        let (store, url, path) = store_with_ada("expire").await;
        let thread = ada_thread();
        for content in [
            timed_envelope(1_000, Some(5)),
            timed_envelope(2_000, Some(60)),
            timed_envelope(3_000, None),
        ] {
            store.save_message(&thread, content).await.expect("history");
        }
        let mut book = Expiry::default();
        load_expiry(&store, &url, &mut book, "own", 10_000).await;
        assert_eq!(stored_times(&store, &thread).await, vec![3_000, 2_000]);
        assert_eq!(book.next_due(), Some(62_000));
        let chat = Uuid::from_u128(9).to_string();
        let mut rows = HashMap::from([(chat.clone(), ada_row(&chat, "hello"))]);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let names = HashMap::new();
        let titles = HashMap::new();
        let unread = HashMap::new();
        let gone = expire_due(
            &store, &tx, &mut book, &names, &titles, &mut rows, &unread, "own", 61_999,
        )
        .await;
        assert!(gone.is_empty());
        assert!(rx.try_recv().is_err(), "nothing is due yet");
        // Ada is "own" here, so the message has its "me" id too.
        let gone = expire_due(
            &store, &tx, &mut book, &names, &titles, &mut rows, &unread, &chat, 62_000,
        )
        .await;
        let ids = vec![
            signal_message_id(2_000, &chat),
            signal_message_id(2_000, "me"),
        ];
        assert_eq!(gone, ids);
        assert!(matches!(
            rx.try_recv(),
            Ok(AdapterEvent::MessagesRemoved { message_ids, .. }) if message_ids == ids
        ));
        assert_eq!(stored_times(&store, &thread).await, vec![3_000]);
        assert_eq!(book.next_due(), None);
        store.close().await.ok();
        let _ = std::fs::remove_file(&path);
    }

    /// A message that nobody read stays after a restart, and its timer
    /// starts at the read. A read that started a timer before the restart
    /// counts from that read.
    #[tokio::test]
    async fn the_timers_and_the_waiting_messages_survive_a_restart() {
        let (store, url, path) = store_with_ada("expire-restart").await;
        let thread = ada_thread();
        let chat = Uuid::from_u128(9).to_string();
        let mut book = Expiry::default();
        load_expiry(&store, &url, &mut book, "own", 1_000).await;
        let read = timed_envelope(1_000, Some(100));
        let waiting = timed_envelope(2_000, Some(5));
        for content in [&read, &waiting] {
            store
                .save_message(&thread, content.clone())
                .await
                .expect("history");
        }
        track_live(&mut book, &read, Some(&chat), 50_000);
        track_live(&mut book, &waiting, None, 50_000);
        save_timers(&url, &mut book, false).await;
        assert!(book.changes().is_empty(), "the store has each change");

        // The helper starts again one minute later.
        let mut book = Expiry::default();
        load_expiry(&store, &url, &mut book, "own", 110_000).await;
        assert_eq!(stored_times(&store, &thread).await, vec![2_000, 1_000]);
        assert_eq!(book.next_due(), Some(150_000), "the read time stays");
        book.read_chat(&chat, u64::MAX, 120_000);
        assert_eq!(book.next_due(), Some(125_000));
        save_timers(&url, &mut book, false).await;

        // Both timers end while the app is closed.
        let mut book = Expiry::default();
        load_expiry(&store, &url, &mut book, "own", 900_000).await;
        assert!(stored_times(&store, &thread).await.is_empty());
        let mut book = Expiry::default();
        assert_eq!(load_timers(&url, &mut book).await, Ok(true));
        assert_eq!(book.next_due(), None, "the records are gone too");
        store.close().await.ok();
        let _ = std::fs::remove_file(&path);
    }

    /// The app stopped between a message and its record: the next link finds
    /// the message, and it waits for a read.
    #[tokio::test]
    async fn a_message_with_no_record_waits_for_a_read() {
        let (store, url, path) = store_with_ada("expire-gap").await;
        let thread = ada_thread();
        let mut book = Expiry::default();
        load_expiry(&store, &url, &mut book, "own", 1_000).await;
        store
            .save_message(&thread, timed_envelope(2_000, Some(5)))
            .await
            .expect("history");
        let mut book = Expiry::default();
        load_expiry(&store, &url, &mut book, "own", 900_000).await;
        assert_eq!(stored_times(&store, &thread).await, vec![2_000]);
        assert_eq!(book.next_due(), None);
        assert!(book.knows(&signal_message_id(2_000, &Uuid::from_u128(9).to_string())));
        store.close().await.ok();
        let _ = std::fs::remove_file(&path);
    }

    /// A message that this app sent is in the store with this account as its
    /// sender. A link finds it in its own chat, and it does not wait for a
    /// read.
    #[tokio::test]
    async fn a_stored_own_message_leaves_its_chat() {
        let (store, url, path) = store_with_ada("expire-own").await;
        let thread = ada_thread();
        let own = Uuid::from_u128(77);
        for (first_link, sent) in [(true, 1_000_u32), (false, 100_000)] {
            let mut content = timed_envelope(sent.into(), Some(5));
            let sent = u64::from(sent);
            content.metadata.sender = ServiceId::Aci(own.into());
            store.save_message(&thread, content).await.expect("history");
            let mut book = Expiry::default();
            load_expiry(&store, &url, &mut book, &own.to_string(), sent + 1_000).await;
            assert_eq!(book.next_due(), Some(sent + 5_000), "{first_link}");
            let due = book.take_due(u64::MAX);
            assert_eq!(due[0].chat, Uuid::from_u128(9).to_string());
            // The app was closed when the timer ended.
            let mut book = Expiry::default();
            load_expiry(&store, &url, &mut book, &own.to_string(), sent + 9_000).await;
            assert!(stored_times(&store, &thread).await.is_empty());
        }
        store.close().await.ok();
        let _ = std::fs::remove_file(&path);
    }

    /// The timer of a live message of another person starts when its chat
    /// is read. In the open chat it starts at once.
    #[test]
    fn a_live_message_starts_its_timer_at_the_read() {
        let chat = Uuid::from_u128(9).to_string();
        let mut book = Expiry::default();
        track_live(&mut book, &timed_envelope(1_000, Some(10)), None, 5_000);
        assert_eq!(book.next_due(), None);
        book.read_chat(&chat, u64::MAX, 20_000);
        assert_eq!(book.next_due(), Some(30_000));

        let mut book = Expiry::default();
        track_live(
            &mut book,
            &timed_envelope(1_000, Some(10)),
            Some(&chat),
            5_000,
        );
        assert_eq!(book.next_due(), Some(15_000));

        let mut book = Expiry::default();
        track_live(&mut book, &timed_envelope(1_000, None), Some(&chat), 5_000);
        assert_eq!(book.next_due(), None, "no timer, no expiry");
    }

    /// A read on the phone starts the timer of that message and of the older
    /// ones, also of a message from before a restart. The time of the read
    /// is the time of the sync message.
    #[test]
    fn a_read_on_the_phone_starts_the_timers() {
        let ada = Uuid::from_u128(9).to_string();
        let mut book = Expiry::default();
        for millis in [1_000, 2_000, 3_000] {
            track_live(&mut book, &timed_envelope(millis, Some(10)), None, 5_000);
        }
        let mut sync = sync_envelope(Default::default());
        sync.metadata.client_timestamp =
            chrono::DateTime::from_timestamp_millis(20_000).expect("time");
        if let ContentBody::SynchronizeMessage(message) = &mut sync.body {
            message.content = None;
            message.read = vec![presage::libsignal_service::proto::sync_message::Read {
                sender_aci: Some(ada),
                timestamp: Some(2_000),
                ..Default::default()
            }];
        }
        let unread = super::super::read_sync::ReadBook::default();
        start_read_timers(&mut book, &sync, &unread, 90_000);
        assert_eq!(book.next_due(), Some(30_000));
        assert_eq!(book.take_due(u64::MAX).len(), 2, "the newest one waits");
    }

    /// A delete that names the chat and the author by phone number finds the
    /// contact with that number. A number with no contact changes nothing.
    #[tokio::test]
    async fn a_delete_by_phone_number_finds_the_contact() {
        use presage::libsignal_service::proto::sync_message::DeleteForMe;
        use presage::libsignal_service::proto::sync_message::delete_for_me::MessageDeletes;
        use presage::libsignal_service::proto::{
            AddressableMessage, ConversationIdentifier, addressable_message::Author,
            conversation_identifier::Identifier,
        };
        let (mut store, _url, path) = store_with_ada("delete-number").await;
        let mut ada = store
            .contacts()
            .await
            .expect("contacts")
            .flatten()
            .next()
            .expect("ada");
        ada.phone_number = "+4915112345678".parse().ok();
        assert!(ada.phone_number.is_some());
        store.save_contact(&ada).await.expect("contact");
        let thread = ada_thread();
        store
            .save_message(&thread, envelope_at(Uuid::from_u128(9), "old", 1_000))
            .await
            .expect("history");
        let delete = |number: &str| {
            sync_envelope(DeleteForMe {
                message_deletes: vec![MessageDeletes {
                    conversation: Some(ConversationIdentifier {
                        identifier: Some(Identifier::ThreadE164(number.into())),
                    }),
                    messages: vec![AddressableMessage {
                        author: Some(Author::AuthorE164(number.into())),
                        sent_timestamp: Some(1_000),
                    }],
                }],
                ..Default::default()
            })
        };
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut marks = super::super::chat_delete::DeletedChats::default();
        apply_delete_for_me(
            &store,
            &tx,
            &delete("+4915100000000"),
            &mut marks,
            OWN,
            60_000,
        )
        .await;
        assert!(rx.try_recv().is_err(), "an unknown number changes nothing");
        assert_eq!(stored_times(&store, &thread).await, vec![1_000]);
        apply_delete_for_me(
            &store,
            &tx,
            &delete("+4915112345678"),
            &mut marks,
            OWN,
            60_000,
        )
        .await;
        let chat = Uuid::from_u128(9).to_string();
        assert_eq!(
            removed_ids(&mut rx),
            vec![vec![signal_message_id(1_000, &chat)]]
        );
        assert!(stored_times(&store, &thread).await.is_empty());
        store.close().await.ok();
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_thread_name_reads_back() {
        for thread in [ada_thread(), Thread::Group([0xa5; 32])] {
            assert_eq!(thread_of_name(&thread_name(&thread)), Some(thread));
        }
        for name in ["", "c:", "g:12", "x:1"] {
            assert_eq!(thread_of_name(name), None, "{name}");
        }
    }

    // endregion
}
