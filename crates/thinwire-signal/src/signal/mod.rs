// SPDX-License-Identifier: AGPL-3.0-only
//! Signal adapter (presage / libsignal, AGPL).
//!
//! The adapter runs in the `thinwire-signal-helper` process (ADR 0013). The
//! default build keeps a stub and does not open a network session. Feature
//! `signal-local` may link a secondary device only after the UI has accepted
//! the full-screen notice. Secrets and message text never travel on commands
//! and are not logged.

mod chat_delete;
mod device;
mod expire;
mod group;
mod message;
mod names;
mod path;
pub use path::{
    SessionLock, SessionLockError, clear_voice_files, lock_session, set_account, set_session_dir,
};
mod react;
mod read_sync;
mod reconnect;
mod time;
mod wake;

#[cfg(feature = "signal-local")]
mod blurhash;
#[cfg(feature = "signal-local")]
mod cipher;
#[cfg(feature = "signal-local")]
mod live;
#[cfg(feature = "signal-local")]
mod media;
#[cfg(feature = "signal-local")]
mod owner;
#[cfg(feature = "signal-local")]
mod retained_files;

#[cfg(feature = "signal-local")]
use std::sync::Arc;

use thinwire_protocol::AccountState;
use thinwire_protocol::{
    AdapterCommand, AdapterError, AdapterEvent, AdapterStatus, EventTx, ProtocolAdapter,
    ProtocolCapabilities, ProtocolId, RedactedPairingSecret, SupportClass, User, emit_account,
    emit_chat_list_loaded, emit_conversation, emit_history_loaded, emit_message, emit_status,
    emit_stopped, emit_user,
};

#[cfg(not(feature = "signal-local"))]
use device::FeatureOff;
use device::SignalDevice;

#[cfg(not(feature = "signal-local"))]
const CAPABILITY_DETAIL: &str = "Linked secondary device (presage). The signal-local feature is off in this build. No supported third-party API, expect breakage.";

#[cfg(feature = "signal-local")]
const CAPABILITY_DETAIL: &str = "Linked secondary device (presage) in the thinwire-signal-helper process. Experimental. No supported third-party API, expect breakage.";

const CAPABILITIES: ProtocolCapabilities = ProtocolCapabilities {
    id: ProtocolId::Signal,
    support: SupportClass::Experimental,
    short_label: "Experimental · expect breakage",
    detail: CAPABILITY_DETAIL,
    official_api: false,
    allows_user_account_automation: false,
    sends_text: true,
    // The Signal adapter answers LoadOlderMessages (ADR 0010 rule 10).
    pages_history: true,
    sends_media: cfg!(feature = "signal-local"),
    message_actions: thinwire_protocol::MessageActions::NONE,
    typing: false,
    mentions: false,
    finds_mentions: false,
    message_search: false,
    mark_read: true,
    calls: false,
    adapter_call_sound: false,
    voice_calls_only: false,
};

const NOTICE_REQUIRED: &str =
    "Signal linking is refused until the full-screen Signal notice is accepted";

pub(crate) const FEATURE_OFF: &str =
    "signal-local is off in this build. No Signal session is started.";

/// Join budget for the Signal thread. The app closes the window at 5 seconds.
#[cfg(feature = "signal-local")]
const SHUTDOWN_LIMIT: std::time::Duration = std::time::Duration::from_secs(4);

// The adapter runs in the helper process (ADR 0013). The helper waits
// `ADAPTER_STOP_WAIT` for `Stopped`, so the adapter's own bound must be
// below it. Else the helper ends before the client closed its store.
#[cfg(feature = "signal-local")]
const _: () =
    assert!(SHUTDOWN_LIMIT.as_millis() < thinwire_protocol::helper::ADAPTER_STOP_WAIT.as_millis());

enum Engine {
    /// Test double and the feature-off stub. A `signal-local` library build
    /// uses `Live`; tests still construct this variant.
    #[cfg_attr(feature = "signal-local", allow(dead_code))]
    Sync(Box<dyn SignalDevice>),
    #[cfg(feature = "signal-local")]
    Live(Arc<live::Session>),
}

/// Signal adapter. Network linking exists only with `signal-local`
/// and only after [`AdapterCommand::SignalAcknowledgeNotice`].
pub struct SignalAdapter {
    notice_accepted: bool,
    engine: Engine,
    /// Chat the user is looking at. `ViewChat` sets it.
    viewed: Option<String>,
    #[cfg(feature = "signal-local")]
    link: Option<owner::Handle>,
}

/// Library tests keep this off so an acknowledgement does not open the
/// user's Signal session. The helper process leaves it on.
#[cfg(all(test, feature = "signal-local"))]
static RESUME_ON_ACKNOWLEDGE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

impl SignalAdapter {
    #[must_use]
    pub fn new() -> Self {
        Self {
            notice_accepted: false,
            #[cfg(feature = "signal-local")]
            engine: Engine::Live(Arc::new(live::Session::new())),
            #[cfg(not(feature = "signal-local"))]
            engine: Engine::Sync(Box::new(FeatureOff)),
            viewed: None,
            #[cfg(feature = "signal-local")]
            link: None,
        }
    }

    #[cfg(test)]
    fn with_device(device: impl SignalDevice + 'static) -> Self {
        Self {
            notice_accepted: false,
            engine: Engine::Sync(Box::new(device)),
            viewed: None,
            #[cfg(feature = "signal-local")]
            link: None,
        }
    }

    #[must_use]
    pub const fn capabilities() -> ProtocolCapabilities {
        CAPABILITIES
    }

    fn acknowledge(&mut self, events: &EventTx) -> Result<(), AdapterError> {
        self.notice_accepted = true;
        emit_status(
            events,
            ProtocolId::Signal,
            AdapterStatus::Stubbed,
            "Signal notice accepted. No session has started.",
        );
        self.resume_linked_session(events);
        Ok(())
    }

    /// A remembered notice starts the helper with this command. When a
    /// registration is already on disk, open it. A new link still waits for
    /// `SignalBeginLink`, so this does not show a QR code.
    fn resume_linked_session(&mut self, events: &EventTx) {
        #[cfg(feature = "signal-local")]
        {
            #[cfg(test)]
            if !RESUME_ON_ACKNOWLEDGE.load(std::sync::atomic::Ordering::Relaxed) {
                return;
            }
            if matches!(self.engine, Engine::Live(_)) {
                self.owner_handle().resume(events);
            }
        }
        #[cfg(not(feature = "signal-local"))]
        let _ = (self, events);
    }

    #[cfg(feature = "signal-local")]
    fn owner_handle(&mut self) -> &owner::Handle {
        let Engine::Live(session) = &self.engine else {
            unreachable!("link owner is only for the live engine");
        };
        if self.link.is_none() {
            self.link = Some(link_owner(session));
        }
        self.link.as_ref().expect("owner")
    }

    fn begin_link(&mut self, events: &EventTx, generation: u64) -> Result<(), AdapterError> {
        if !self.notice_accepted {
            return Err(AdapterError::Refused {
                protocol: ProtocolId::Signal,
                reason: NOTICE_REQUIRED,
            });
        }
        #[cfg(feature = "signal-local")]
        if matches!(self.engine, Engine::Live(_)) {
            self.owner_handle().begin(generation, events);
            return Ok(());
        }
        self.link_device(events, generation)
    }

    /// Read the session key again and open the saved session. This is not a
    /// new link. A wrong key tries the move-aside again and deletes nothing.
    fn retry_store_key(&mut self, events: &EventTx) -> Result<(), AdapterError> {
        #[cfg(feature = "signal-local")]
        if matches!(self.engine, Engine::Live(_)) {
            self.owner_handle().retry_key(events);
            return Ok(());
        }
        let _ = events;
        Err(AdapterError::Unavailable {
            protocol: ProtocolId::Signal,
            reason: "Signal is not reading a session key",
        })
    }

    fn link_device(&mut self, events: &EventTx, generation: u64) -> Result<(), AdapterError> {
        match &mut self.engine {
            Engine::Sync(device) => match device.link() {
                Ok(Some(url)) => {
                    let _ = events.send(AdapterEvent::SignalQr {
                        code: RedactedPairingSecret::new(url),
                        generation,
                    });
                    emit_account(events, ProtocolId::Signal, AccountState::Linked);
                    emit_status(
                        events,
                        ProtocolId::Signal,
                        AdapterStatus::Ready,
                        "Signal device linked in this process.",
                    );
                    Ok(())
                }
                Ok(None) => {
                    emit_account(events, ProtocolId::Signal, AccountState::Linked);
                    emit_status(
                        events,
                        ProtocolId::Signal,
                        AdapterStatus::Ready,
                        "Signal device was already linked.",
                    );
                    Ok(())
                }
                Err(FEATURE_OFF) => Err(AdapterError::Unavailable {
                    protocol: ProtocolId::Signal,
                    reason: FEATURE_OFF,
                }),
                Err(reason) => Err(AdapterError::Unavailable {
                    protocol: ProtocolId::Signal,
                    reason,
                }),
            },
            #[cfg(feature = "signal-local")]
            Engine::Live(_) => Ok(()),
        }
    }

    fn cancel_link(&mut self, events: &EventTx) -> Result<(), AdapterError> {
        self.notice_accepted = false;
        #[cfg(feature = "signal-local")]
        if matches!(self.engine, Engine::Live(_)) {
            self.owner_handle().cancel(events);
            return Ok(());
        }
        emit_account(events, ProtocolId::Signal, AccountState::Unlinked);
        emit_status(
            events,
            ProtocolId::Signal,
            AdapterStatus::Stubbed,
            "Signal linking cancelled. No session is running.",
        );
        Ok(())
    }

    /// The user unlinks the account. The link owner asks Signal to remove
    /// this device, deletes the live session, and sends `Unlinked`. The
    /// previous accounts under `retained/` stay.
    fn unlink(&mut self, events: &EventTx) -> Result<(), AdapterError> {
        self.notice_accepted = false;
        #[cfg(feature = "signal-local")]
        if matches!(self.engine, Engine::Live(_)) {
            self.owner_handle().unlink(events);
            return Ok(());
        }
        emit_account(events, ProtocolId::Signal, AccountState::Unlinked);
        emit_status(
            events,
            ProtocolId::Signal,
            AdapterStatus::Stubbed,
            "Signal is unlinked. No session is running.",
        );
        Ok(())
    }

    fn load_chats(&mut self, events: &EventTx) -> Result<(), AdapterError> {
        match &mut self.engine {
            Engine::Sync(device) => {
                let chats = device.chats().map_err(|reason| AdapterError::Unavailable {
                    protocol: ProtocolId::Signal,
                    reason,
                })?;
                for chat in chats {
                    emit_conversation(events, chat);
                }
                emit_chat_list_loaded(events, ProtocolId::Signal);
                Ok(())
            }
            #[cfg(feature = "signal-local")]
            Engine::Live(session) => {
                if !session.is_active() {
                    return Err(AdapterError::Unavailable {
                        protocol: ProtocolId::Signal,
                        reason: "Signal is not linked",
                    });
                }
                if !session.request_refresh() {
                    emit_chat_list_loaded(events, ProtocolId::Signal);
                }
                Ok(())
            }
        }
    }

    fn load_older(
        &mut self,
        conversation_id: &str,
        before_message_id: &str,
        store_cursor: Option<u64>,
        events: &EventTx,
    ) -> Result<(), AdapterError> {
        #[cfg(feature = "signal-local")]
        if let Engine::Live(session) = &self.engine {
            let queued = session.request_older(
                conversation_id.to_string(),
                before_message_id.to_string(),
                store_cursor,
            );
            if !queued {
                // The retained store is local. Page it with no live worker.
                // A live chat still reports that Signal is not linked.
                let retained = thinwire_protocol::signal_retained_slot(conversation_id).is_some()
                    && live::spawn_retained_older_page(
                        conversation_id.to_string(),
                        before_message_id.to_string(),
                        store_cursor,
                        events.clone(),
                    );
                if !retained {
                    let _ = events.send(AdapterEvent::OlderHistoryLoaded {
                        protocol: ProtocolId::Signal,
                        conversation_id: conversation_id.to_string(),
                        before_message_id: before_message_id.to_string(),
                        more: true,
                        note: Some("Signal is not linked".to_string()),
                        topic: None,
                        store_cursor: None,
                    });
                }
            }
            return Ok(());
        }
        let _ = (conversation_id, before_message_id, store_cursor);
        let _ = events.send(AdapterEvent::OlderHistoryLoaded {
            protocol: ProtocolId::Signal,
            conversation_id: conversation_id.to_string(),
            before_message_id: before_message_id.to_string(),
            more: false,
            note: None,
            topic: None,
            store_cursor: None,
        });
        Ok(())
    }

    fn open_chat(&mut self, conversation_id: &str, events: &EventTx) -> Result<(), AdapterError> {
        match &mut self.engine {
            Engine::Sync(device) => {
                match device.history(conversation_id) {
                    Ok(history) => {
                        for message in history {
                            // The test device knows no name but the id.
                            if let Some(id) = &message.sender_id {
                                let user = User::named(id.clone(), id.as_str());
                                emit_user(events, ProtocolId::Signal, user);
                            }
                            emit_message(events, message);
                        }
                        emit_history_loaded(events, ProtocolId::Signal, conversation_id);
                    }
                    Err(reason) => {
                        let _ = events.send(AdapterEvent::CommandFailed {
                            protocol: ProtocolId::Signal,
                            conversation_id: Some(conversation_id.to_string()),
                            detail: reason.to_string(),
                        });
                    }
                }
                Ok(())
            }
            #[cfg(feature = "signal-local")]
            Engine::Live(session) => {
                let cursor = session.history_resume_cursor(conversation_id);
                emit_status(
                    events,
                    ProtocolId::Signal,
                    AdapterStatus::Ready,
                    "Signal history was loaded with the chat list.",
                );
                let _ = events.send(AdapterEvent::HistoryLoaded {
                    protocol: ProtocolId::Signal,
                    conversation_id: conversation_id.to_string(),
                    store_cursor: cursor,
                });
                Ok(())
            }
        }
    }

    fn send_text(
        &mut self,
        conversation_id: &str,
        body: &str,
        request: u64,
        reply_to: Option<String>,
        events: &EventTx,
    ) -> Result<(), AdapterError> {
        // The test device has no replies.
        #[cfg(not(feature = "signal-local"))]
        let _ = &reply_to;
        match &mut self.engine {
            Engine::Sync(device) => {
                match device.send(conversation_id, body) {
                    Ok(message) => {
                        emit_message(events, message);
                        thinwire_protocol::emit_send_accepted(
                            events,
                            ProtocolId::Signal,
                            conversation_id,
                            request,
                        );
                    }
                    Err(_) => thinwire_protocol::emit_send_rejected(
                        events,
                        ProtocolId::Signal,
                        conversation_id,
                        request,
                    ),
                }
                Ok(())
            }
            #[cfg(feature = "signal-local")]
            Engine::Live(session) => {
                let queued = session.submit(live::Outbound {
                    conversation_id: conversation_id.to_string(),
                    body: body.to_string(),
                    request,
                    files: Vec::new(),
                    reply_to,
                });
                if !queued {
                    thinwire_protocol::emit_send_rejected(
                        events,
                        ProtocolId::Signal,
                        conversation_id,
                        request,
                    );
                }
                Ok(())
            }
        }
    }

    /// Photos and videos go out in one Signal message, with the text. Only
    /// the live client sends them.
    fn send_media(
        &mut self,
        conversation_id: &str,
        caption: &str,
        files: Vec<thinwire_protocol::OutgoingFile>,
        request: u64,
        events: &EventTx,
    ) -> Result<(), AdapterError> {
        let queued = match &mut self.engine {
            Engine::Sync(_) => false,
            #[cfg(feature = "signal-local")]
            Engine::Live(session) => {
                !files.is_empty()
                    && session.submit(live::Outbound {
                        conversation_id: conversation_id.to_string(),
                        body: caption.to_string(),
                        request,
                        files,
                        reply_to: None,
                    })
            }
        };
        if !queued {
            #[cfg(not(feature = "signal-local"))]
            let _ = (caption, files);
            thinwire_protocol::emit_send_rejected(
                events,
                ProtocolId::Signal,
                conversation_id,
                request,
            );
        }
        Ok(())
    }

    fn resend(
        &mut self,
        conversation_id: &str,
        message_id: &str,
        request: u64,
        events: &EventTx,
    ) -> Result<(), AdapterError> {
        match &mut self.engine {
            Engine::Sync(device) => {
                match device.resend(conversation_id, message_id) {
                    Ok(message) => {
                        emit_message(events, message);
                        thinwire_protocol::emit_send_accepted(
                            events,
                            ProtocolId::Signal,
                            conversation_id,
                            request,
                        );
                    }
                    Err(_) => thinwire_protocol::emit_send_rejected(
                        events,
                        ProtocolId::Signal,
                        conversation_id,
                        request,
                    ),
                }
                Ok(())
            }
            #[cfg(feature = "signal-local")]
            Engine::Live(session) => {
                let session = Arc::clone(session);
                let conversation_id = conversation_id.to_string();
                let message_id = message_id.to_string();
                let task_events = events.clone();
                tokio::spawn(async move {
                    let Some(body) = session.recall(&message_id).await else {
                        thinwire_protocol::emit_send_rejected(
                            &task_events,
                            ProtocolId::Signal,
                            conversation_id,
                            request,
                        );
                        return;
                    };
                    let queued = session.submit(live::Outbound {
                        conversation_id: conversation_id.clone(),
                        body,
                        request,
                        files: Vec::new(),
                        reply_to: None,
                    });
                    if !queued {
                        thinwire_protocol::emit_send_rejected(
                            &task_events,
                            ProtocolId::Signal,
                            conversation_id,
                            request,
                        );
                    }
                });
                Ok(())
            }
        }
    }
}

#[cfg(feature = "signal-local")]
fn link_owner(session: &Arc<live::Session>) -> owner::Handle {
    let session = Arc::clone(session);
    owner::Handle::spawn(Arc::clone(&session), Box::new(spawn_worker))
}

/// Stack of the `thinwire-signal` thread.
///
/// The worker future value is small. A debug build of the Presage receive
/// path still uses more than the 2 MiB default stack after `open_chat` /
/// `view_chat`. 16 MiB is the size that kept that build up.
#[cfg(feature = "signal-local")]
const WORKER_STACK: usize = 16 * 1024 * 1024;

#[cfg(feature = "signal-local")]
fn spawn_worker(session: &Arc<live::Session>, events: &EventTx) -> Option<SignalWorker> {
    let resume_only = session.resume_only();
    let (token, wake) = session.begin_attempt();
    session.mark_active();
    let session = Arc::clone(session);
    let task_events = events.clone();
    // Presage's store is not `Send`. It runs on its own current-thread
    // runtime, off the UI thread.
    let (abort_tx, abort_rx) = std::sync::mpsc::sync_channel(1);
    let thread = std::thread::Builder::new()
        .name("thinwire-signal".into())
        // Debug Presage calls use more than the 2 MiB default stack.
        .stack_size(WORKER_STACK)
        .spawn(move || {
            let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                emit_status(
                    &task_events,
                    ProtocolId::Signal,
                    AdapterStatus::Error,
                    "Signal worker runtime could not start. No session was opened.",
                );
                return;
            };
            // Keep the worker future on the heap. This stack is for the poll.
            let worker = Box::pin(live::run(session, token, wake, task_events, resume_only));
            let local = tokio::task::LocalSet::new();
            local.block_on(&runtime, async move {
                let task = tokio::task::spawn_local(worker);
                let _ = abort_tx.send(task.abort_handle());
                let _ = task.await;
            });
        })
        .ok()?;
    let abort = abort_rx
        .recv_timeout(std::time::Duration::from_secs(2))
        .ok()?;
    Some(SignalWorker { thread, abort })
}

#[cfg_attr(not(feature = "signal-local"), allow(dead_code))]
pub(super) struct SignalWorker {
    pub(super) thread: std::thread::JoinHandle<()>,
    pub(super) abort: tokio::task::AbortHandle,
}

/// Join the worker inside `limit`. That bound is 4 seconds, under the 5 second
/// close deadline. The caller runs this on `spawn_blocking`, not the host thread.
#[cfg_attr(not(feature = "signal-local"), allow(dead_code))]
pub(super) fn finish_worker(worker: SignalWorker, limit: std::time::Duration) {
    let SignalWorker { thread, abort } = worker;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = thread.join();
        let _ = tx.send(());
    });
    let started = std::time::Instant::now();
    let grace = limit / 4;
    let first = limit.saturating_sub(grace);
    if rx.recv_timeout(first).is_err() {
        abort.abort();
        let left = limit.saturating_sub(started.elapsed());
        let _ = rx.recv_timeout(left);
    }
}

#[cfg(all(test, feature = "signal-local"))]
impl SignalAdapter {
    fn install_worker_for_test(&mut self, worker: SignalWorker) {
        let Engine::Live(session) = &self.engine else {
            return;
        };
        if self.link.is_none() {
            self.link = Some(link_owner(session));
        }
        self.owner_handle().attach(worker);
    }
}

impl Default for SignalAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl ProtocolAdapter for SignalAdapter {
    fn id(&self) -> ProtocolId {
        ProtocolId::Signal
    }

    fn capabilities(&self) -> ProtocolCapabilities {
        CAPABILITIES
    }

    fn start(&mut self, events: EventTx) {
        tracing::info!("signal adapter start");
        emit_status(
            &events,
            ProtocolId::Signal,
            AdapterStatus::Stubbed,
            CAPABILITIES.detail,
        );
    }

    /// Stop the worker, join it within [`SHUTDOWN_LIMIT`], then emit `Stopped`.
    fn shutdown(&mut self, events: &EventTx) {
        self.notice_accepted = false;
        #[cfg(feature = "signal-local")]
        {
            if matches!(self.engine, Engine::Live(_)) {
                self.owner_handle().shutdown(events);
            } else {
                emit_stopped(events, ProtocolId::Signal);
            }
        }
        #[cfg(not(feature = "signal-local"))]
        emit_stopped(events, ProtocolId::Signal);
    }

    fn handle(&mut self, command: AdapterCommand, events: &EventTx) -> Result<(), AdapterError> {
        match command {
            AdapterCommand::Connect {
                protocol: ProtocolId::Signal,
            } => {
                emit_status(
                    events,
                    ProtocolId::Signal,
                    AdapterStatus::Stubbed,
                    CAPABILITIES.detail,
                );
                Ok(())
            }
            AdapterCommand::Disconnect {
                protocol: ProtocolId::Signal,
            }
            | AdapterCommand::SignalCancelLink => self.cancel_link(events),
            AdapterCommand::Unlink {
                protocol: ProtocolId::Signal,
            } => self.unlink(events),
            AdapterCommand::SignalAcknowledgeNotice => self.acknowledge(events),
            AdapterCommand::SignalBeginLink { generation } => self.begin_link(events, generation),
            AdapterCommand::RetryStoreKey {
                protocol: ProtocolId::Signal,
            } => self.retry_store_key(events),
            AdapterCommand::ResendMessage {
                protocol: ProtocolId::Signal,
                conversation_id,
                message_id,
                request,
            } => self.resend(&conversation_id, &message_id, request, events),
            AdapterCommand::LoadChats {
                protocol: ProtocolId::Signal,
            } => self.load_chats(events),
            AdapterCommand::OpenChat {
                protocol: ProtocolId::Signal,
                conversation_id,
            } => self.open_chat(&conversation_id, events),
            AdapterCommand::LoadOlderMessages {
                protocol: ProtocolId::Signal,
                conversation_id,
                before_message_id,
                store_cursor,
            } => self.load_older(&conversation_id, &before_message_id, store_cursor, events),
            AdapterCommand::SendText {
                protocol: ProtocolId::Signal,
                conversation_id,
                body,
                request,
                reply_to,
            } => self.send_text(&conversation_id, &body, request, reply_to, events),
            AdapterCommand::React {
                protocol: ProtocolId::Signal,
                conversation_id,
                message_id,
                emoji,
                add,
            } => {
                #[cfg(not(feature = "signal-local"))]
                let _ = (&message_id, &emoji, add);
                let queued = match &self.engine {
                    Engine::Sync(_) => false,
                    #[cfg(feature = "signal-local")]
                    Engine::Live(session) => {
                        session.request_react(conversation_id.clone(), message_id, emoji, add)
                    }
                };
                if !queued {
                    menu_refused(events, conversation_id);
                }
                Ok(())
            }
            AdapterCommand::DeleteMessage {
                protocol: ProtocolId::Signal,
                conversation_id,
                message_id,
                for_everyone,
            } => {
                #[cfg(not(feature = "signal-local"))]
                let _ = &message_id;
                // Signal has no delete for one account.
                let queued = for_everyone
                    && match &self.engine {
                        Engine::Sync(_) => false,
                        #[cfg(feature = "signal-local")]
                        Engine::Live(session) => {
                            session.request_delete(conversation_id.clone(), message_id)
                        }
                    };
                if !queued {
                    menu_refused(events, conversation_id);
                }
                Ok(())
            }
            AdapterCommand::SendMedia {
                protocol: ProtocolId::Signal,
                conversation_id,
                caption,
                files,
                request,
                ..
            } => self.send_media(&conversation_id, &caption, files, request, events),
            AdapterCommand::SetAutoDownload {
                protocol: ProtocolId::Signal,
                on,
            } => {
                #[cfg(feature = "signal-local")]
                if let Engine::Live(session) = &self.engine {
                    session.set_auto_download(on);
                }
                #[cfg(not(feature = "signal-local"))]
                let _ = on;
                Ok(())
            }
            AdapterCommand::MarkRead {
                protocol: ProtocolId::Signal,
                conversation_id,
            } => {
                #[cfg(feature = "signal-local")]
                if let Engine::Live(session) = &self.engine {
                    session.request_mark_read(conversation_id);
                }
                #[cfg(not(feature = "signal-local"))]
                let _ = conversation_id;
                Ok(())
            }
            AdapterCommand::LoadChatPicture {
                protocol: ProtocolId::Signal,
                conversation_id,
            } => {
                #[cfg(feature = "signal-local")]
                if let Engine::Live(session) = &self.engine {
                    session.chat_shown(conversation_id);
                }
                #[cfg(not(feature = "signal-local"))]
                let _ = conversation_id;
                Ok(())
            }
            AdapterCommand::DownloadVoice {
                protocol: ProtocolId::Signal,
                file_id,
            } => {
                let queued = match &self.engine {
                    Engine::Sync(_) => false,
                    #[cfg(feature = "signal-local")]
                    Engine::Live(session) => session.request_voice(file_id),
                };
                if !queued {
                    let _ = events.send(AdapterEvent::VoiceFailed {
                        protocol: ProtocolId::Signal,
                        file_id,
                        stop: thinwire_protocol::VoiceStop::Unplayable,
                    });
                }
                Ok(())
            }
            AdapterCommand::DownloadVideo {
                protocol: ProtocolId::Signal,
                file_id,
            } => {
                let queued = match &self.engine {
                    Engine::Sync(_) => false,
                    #[cfg(feature = "signal-local")]
                    Engine::Live(session) => session.request_video(file_id),
                };
                if !queued {
                    let _ = events.send(AdapterEvent::VideoFailed {
                        protocol: ProtocolId::Signal,
                        file_id,
                    });
                }
                Ok(())
            }
            _ => Err(AdapterError::Unavailable {
                protocol: ProtocolId::Signal,
                reason: "command is not handled by the Signal adapter",
            }),
        }
    }

    fn view_chat(&mut self, conversation_id: Option<&str>, _events: &EventTx) {
        self.viewed = conversation_id.map(str::to_string);
        #[cfg(feature = "signal-local")]
        if let Engine::Live(session) = &self.engine {
            session.set_viewed(self.viewed.clone());
            session.request_viewed(self.viewed.clone());
        }
    }
}

/// A reaction or a delete with no live client, or a delete for one account.
fn menu_refused(events: &EventTx, conversation_id: String) {
    let _ = events.send(AdapterEvent::CommandFailed {
        protocol: ProtocolId::Signal,
        conversation_id: Some(conversation_id),
        detail: "Signal can't do that now. Signal deletes only for everyone.".to_string(),
    });
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use device::FakeDevice;
    use thinwire_protocol::AdapterEvent;
    use thinwire_protocol::ProtocolAdapter;
    use thinwire_protocol::{ChatMessage, Conversation};
    use tokio::sync::mpsc::unbounded_channel;

    fn sample_chat() -> Conversation {
        Conversation {
            protocol: ProtocolId::Signal,
            id: "chat-1".into(),
            title: "Ada".into(),
            participant: "chat-1".into(),
            preview: String::new(),
            unread: 0,
            order: 1,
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

    fn sample_history() -> ChatMessage {
        ChatMessage {
            protocol: ProtocolId::Signal,
            conversation_id: "chat-1".into(),
            id: "signal:chat-1:1".into(),
            body: "hello from the fixture".into(),
            outbound: false,
            delivery: thinwire_protocol::Delivery::Sent,
            sent_at: 0,
            arrival: thinwire_protocol::Arrival::History,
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
            sender_id: Some(thinwire_protocol::UserId::new("Ada")),
            mentions_me: false,
        }
    }

    fn fake() -> SignalAdapter {
        let mut history = HashMap::new();
        history.insert("chat-1".into(), vec![sample_history()]);
        SignalAdapter::with_device(FakeDevice::with_inbox(
            "sgnl://provision-do-not-log",
            vec![sample_chat()],
            history,
        ))
    }

    fn drain(rx: &mut tokio::sync::mpsc::UnboundedReceiver<AdapterEvent>) -> Vec<AdapterEvent> {
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        events
    }

    #[test]
    fn signal_local_bundles_sqlite() {
        // A Windows checkout can have CRLF line ends.
        let manifest = include_str!("../../Cargo.toml").replace("\r\n", "\n");
        let signal_local = manifest
            .lines()
            .skip_while(|line| !line.contains("signal-local ="))
            .take_while(|line| {
                line.contains("signal-local =") || line.trim().ends_with(',') || line.trim() == "]"
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            signal_local.contains("libsqlite3-sys"),
            "signal-local enables bundled sqlcipher"
        );
        assert!(manifest.contains("features = [\n  \"bundled-sqlcipher-vendored-openssl\",\n]"));
        assert!(
            manifest.contains("presage-store-sqlite")
                && manifest.contains("default-features = false"),
            "presage-store-sqlite does not turn on its own SQLCipher feature"
        );
    }

    #[tokio::test]
    async fn the_signal_adapter_passes_the_contract_kit() {
        let mut kit = thinwire_protocol::contract::Contract::new(Box::new(fake()));
        kit.send(AdapterCommand::SignalAcknowledgeNotice);
        kit.send(AdapterCommand::SignalBeginLink { generation: 1 });
        kit.linked().await;
        kit.send(AdapterCommand::LoadChats {
            protocol: ProtocolId::Signal,
        });
        kit.settle().await;
        kit.run_all().await;
    }

    #[test]
    fn view_chat_records_the_open_thread() {
        let mut adapter = SignalAdapter::new();
        let (tx, _rx) = unbounded_channel();
        adapter.view_chat(Some("chat-1"), &tx);
        assert_eq!(adapter.viewed.as_deref(), Some("chat-1"));
        adapter.view_chat(None, &tx);
        assert!(adapter.viewed.is_none());
    }

    #[test]
    fn begin_link_without_notice_is_refused() {
        let (tx, mut rx) = unbounded_channel();
        let mut adapter = fake();
        let error = adapter
            .handle(AdapterCommand::SignalBeginLink { generation: 1 }, &tx)
            .expect_err("notice");
        assert!(matches!(error, AdapterError::Refused { .. }));
        let debug = format!("{error:?} {:?}", drain(&mut rx));
        assert!(!debug.contains("sgnl://"));
        assert!(!debug.contains("provision-do-not-log"));
    }

    #[test]
    fn acknowledge_does_not_mark_ready() {
        let (tx, mut rx) = unbounded_channel();
        let mut adapter = SignalAdapter::new();
        adapter
            .handle(AdapterCommand::SignalAcknowledgeNotice, &tx)
            .expect("ack");
        let events = drain(&mut rx);
        assert!(events.iter().any(|event| matches!(
            event,
            AdapterEvent::Status {
                status: AdapterStatus::Stubbed,
                ..
            }
        )));
        assert!(events.iter().all(|event| !matches!(
            event,
            AdapterEvent::Status {
                status: AdapterStatus::Ready,
                ..
            }
        )));
    }

    #[cfg(feature = "signal-local")]
    #[test]
    fn live_load_chats_emits_chat_list_loaded() {
        let (tx, mut rx) = unbounded_channel();
        let mut adapter = SignalAdapter::new();
        let Engine::Live(session) = &adapter.engine else {
            panic!("live engine");
        };
        session.mark_active();
        adapter
            .handle(
                AdapterCommand::LoadChats {
                    protocol: ProtocolId::Signal,
                },
                &tx,
            )
            .expect("chats");
        let events = drain(&mut rx);
        assert!(events.iter().any(|event| matches!(
            event,
            AdapterEvent::ChatListLoaded {
                protocol: ProtocolId::Signal,
            }
        )));
    }

    #[cfg(feature = "signal-local")]
    #[test]
    fn live_load_chats_asks_the_worker_to_reread() {
        let (tx, _rx) = unbounded_channel();
        let mut adapter = SignalAdapter::new();
        let Engine::Live(session) = &adapter.engine else {
            panic!("live engine");
        };
        session.mark_active();
        let mut job_rx = session.install_jobs_for_test();
        adapter
            .handle(
                AdapterCommand::LoadChats {
                    protocol: ProtocolId::Signal,
                },
                &tx,
            )
            .expect("chats");
        assert!(matches!(job_rx.try_recv(), Ok(live::WorkerJob::Refresh)));
    }

    #[cfg(feature = "signal-local")]
    #[test]
    fn live_open_chat_emits_history_loaded() {
        let (tx, mut rx) = unbounded_channel();
        let mut adapter = SignalAdapter::new();
        let Engine::Live(session) = &adapter.engine else {
            panic!("live engine");
        };
        session.mark_active();
        adapter
            .handle(
                AdapterCommand::OpenChat {
                    protocol: ProtocolId::Signal,
                    conversation_id: "chat-1".into(),
                },
                &tx,
            )
            .expect("history");
        let events = drain(&mut rx);
        assert!(events.iter().any(|event| matches!(
            event,
            AdapterEvent::HistoryLoaded {
                protocol: ProtocolId::Signal,
                conversation_id,
                ..
            } if conversation_id == "chat-1"
        )));
    }

    #[cfg(not(feature = "signal-local"))]
    #[test]
    fn feature_off_refuses_link_after_notice() {
        let (tx, mut rx) = unbounded_channel();
        let mut adapter = SignalAdapter::new();
        adapter
            .handle(AdapterCommand::SignalAcknowledgeNotice, &tx)
            .expect("ack");
        let error = adapter
            .handle(AdapterCommand::SignalBeginLink { generation: 1 }, &tx)
            .expect_err("feature off");
        assert!(matches!(error, AdapterError::Unavailable { .. }));
        let debug = format!("{error:?} {:?}", drain(&mut rx));
        assert!(!debug.contains("sgnl://"));
    }

    #[test]
    fn fake_links_lists_history_and_sends_without_logging_secrets() {
        let (tx, mut rx) = unbounded_channel();
        let mut adapter = fake();
        adapter
            .handle(AdapterCommand::SignalAcknowledgeNotice, &tx)
            .expect("ack");
        adapter
            .handle(AdapterCommand::SignalBeginLink { generation: 1 }, &tx)
            .expect("link");
        let linked = drain(&mut rx);
        let qr = linked.iter().find_map(|event| match event {
            AdapterEvent::SignalQr { code, .. } => Some(code),
            _ => None,
        });
        let qr = qr.expect("qr");
        assert_eq!(qr.reveal(), "sgnl://provision-do-not-log");
        let debug = format!("{linked:?}");
        assert!(debug.contains("<redacted>"));
        assert!(!debug.contains("provision-do-not-log"));

        adapter
            .handle(
                AdapterCommand::LoadChats {
                    protocol: ProtocolId::Signal,
                },
                &tx,
            )
            .expect("chats");
        let chats = drain(&mut rx);
        assert!(chats.iter().any(|event| matches!(
            event,
            AdapterEvent::ConversationUpsert { conversation } if conversation.title == "Ada"
        )));
        assert!(chats.iter().any(|event| matches!(
            event,
            AdapterEvent::ChatListLoaded {
                protocol: ProtocolId::Signal,
            }
        )));

        adapter
            .handle(
                AdapterCommand::OpenChat {
                    protocol: ProtocolId::Signal,
                    conversation_id: "chat-1".into(),
                },
                &tx,
            )
            .expect("history");
        let history = drain(&mut rx);
        assert!(history.iter().any(|event| matches!(
            event,
            AdapterEvent::MessageReceived { message } if message.body == "hello from the fixture"
        )));
        assert!(history.iter().any(|event| matches!(
            event,
            AdapterEvent::HistoryLoaded {
                protocol: ProtocolId::Signal,
                conversation_id,
                ..
            } if conversation_id == "chat-1"
        )));

        adapter
            .handle(
                AdapterCommand::SendText {
                    protocol: ProtocolId::Signal,
                    conversation_id: "chat-1".into(),
                    body: "fixture reply".into(),
                    request: 1,
                    reply_to: None,
                },
                &tx,
            )
            .expect("send");
        let sent = drain(&mut rx);
        assert!(sent.iter().any(|event| matches!(
            event,
            AdapterEvent::MessageReceived { message } if message.outbound && message.body == "fixture reply"
        )));
        assert_eq!(
            sent.iter()
                .filter(|event| matches!(
                    event,
                    AdapterEvent::SendAccepted { request: 1, .. }
                        | AdapterEvent::SendRejected { request: 1, .. }
                ))
                .count(),
            1
        );
        assert!(sent.iter().any(|event| matches!(
            event,
            AdapterEvent::SendAccepted {
                request: 1,
                conversation_id,
                ..
            } if conversation_id == "chat-1"
        )));

        adapter
            .handle(
                AdapterCommand::SendText {
                    protocol: ProtocolId::Signal,
                    conversation_id: "missing".into(),
                    body: "nope".into(),
                    request: 2,
                    reply_to: None,
                },
                &tx,
            )
            .expect("rejected send still resolves");
        let rejected = drain(&mut rx);
        assert_eq!(
            rejected
                .iter()
                .filter(|event| matches!(
                    event,
                    AdapterEvent::SendAccepted { request: 2, .. }
                        | AdapterEvent::SendRejected { request: 2, .. }
                ))
                .count(),
            1
        );
        assert!(
            rejected
                .iter()
                .any(|event| matches!(event, AdapterEvent::SendRejected { request: 2, .. }))
        );
        let command_debug = format!("{:?}", AdapterCommand::SignalBeginLink { generation: 1 });
        assert_eq!(command_debug, "SignalBeginLink { generation: 1 }");
        assert!(!command_debug.contains("fixture reply"));
    }

    #[test]
    fn commands_carry_no_provisioning_material() {
        assert_eq!(
            format!("{:?}", AdapterCommand::SignalBeginLink { generation: 1 }),
            "SignalBeginLink { generation: 1 }"
        );
        assert_eq!(
            format!("{:?}", AdapterCommand::SignalAcknowledgeNotice),
            "SignalAcknowledgeNotice"
        );
        assert_eq!(
            format!("{:?}", AdapterCommand::SignalCancelLink),
            "SignalCancelLink"
        );
    }

    #[test]
    fn a_sled_directory_is_not_the_sqlite_store() {
        let dir = std::env::temp_dir().join(format!(
            "thinwire-signal-sled-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("dir");
        assert!(!path::sled_session_present(&dir));
        std::fs::write(dir.join("db"), b"sled").expect("db");
        assert!(path::sled_session_present(&dir));
        let sqlite = path::sqlite_store_path(&dir);
        assert_eq!(
            sqlite.file_name().and_then(|name| name.to_str()),
            Some(path::SQLITE_FILE)
        );
        assert_ne!(sqlite, dir);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn session_file_is_under_app_data_not_the_crate() {
        let path = path::session_dir(std::path::Path::new("/var/lib/thinwire-test"));
        assert_eq!(
            path,
            std::path::PathBuf::from("/var/lib/thinwire-test/thinwire/signal")
        );
        let manifest = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        assert!(!path.starts_with(manifest));
    }

    #[cfg(unix)]
    #[test]
    fn session_dir_is_user_only() {
        let dir = std::env::temp_dir().join(format!(
            "thinwire-signal-perm-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        path::prepare_session_dir(&dir).expect("dir");
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&dir).expect("meta").permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sources_do_not_trace_message_text_or_provisioning_urls() {
        let sources = [
            include_str!("mod.rs"),
            include_str!("device.rs"),
            include_str!("path.rs"),
            include_str!("live.rs"),
        ];
        for source in sources {
            for line in source.lines() {
                if line.contains("tracing::") {
                    assert!(
                        !line.contains("body") && !line.contains("url") && !line.contains("reveal"),
                        "tracing line must stay static: {line}"
                    );
                }
            }
        }
    }

    /// The default-build adapter follows the parts of the adapter contract
    /// that need no linked device (ADR 0010).
    #[cfg(not(feature = "signal-local"))]
    #[tokio::test]
    async fn the_default_adapter_follows_the_adapter_contract() {
        let mut kit = thinwire_protocol::contract::Contract::new(Box::new(SignalAdapter::new()));
        kit.settle().await;
        kit.check_shutdown().await;
        kit.check_stream();
    }

    #[tokio::test]
    async fn shutdown_reports_stopped() {
        let mut adapter = SignalAdapter::new();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        adapter.shutdown(&tx);
        let event = stopped_event(&mut rx).await;
        assert_eq!(
            event,
            AdapterEvent::Stopped {
                protocol: ProtocolId::Signal
            }
        );
        let src = include_str!("owner.rs");
        assert!(include_str!("mod.rs").contains("from_secs(4)"));
        let shutdown = &src[src.find("async fn shutdown").expect("shutdown")..];
        let shutdown = &shutdown[..shutdown.find("async fn cleanup").expect("cleanup")];
        let join = shutdown.find("cleanup()").expect("join");
        let stopped = shutdown.find("emit_stopped").expect("Stopped");
        assert!(join < stopped, "Stopped only after the worker join");
        let cancel = &src[src.find("async fn cancel").expect("cancel")..];
        let cancel = &cancel[..cancel.find("async fn shutdown").expect("shutdown")];
        let release = cancel.find("cleanup()").expect("cancel joins");
        let status = cancel
            .find("Signal linking cancelled")
            .expect("cancelled status");
        assert!(
            release < status,
            "Cancel reports stopped only after the worker ends"
        );
    }

    /// #174 item 14: Cancel and shutdown emit `Unlinked`. They do not emit
    /// `AccountEnded`. That event is only for a device the phone removed.
    #[tokio::test]
    async fn cancel_and_shutdown_do_not_end_the_account() {
        let mut adapter = SignalAdapter::new();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        adapter.cancel_link(&tx).expect("cancel");
        adapter.shutdown(&tx);
        let mut events = Vec::new();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while let Ok(Some(event)) = tokio::time::timeout_at(deadline, rx.recv()).await {
            let stopped = matches!(event, AdapterEvent::Stopped { .. });
            events.push(event);
            if stopped {
                break;
            }
        }
        assert!(
            events.iter().any(|event| matches!(
                event,
                AdapterEvent::Account {
                    protocol: ProtocolId::Signal,
                    state: AccountState::Unlinked,
                }
            )),
            "cancel unlinks: {events:?}"
        );
        assert!(
            events.iter().any(|event| matches!(
                event,
                AdapterEvent::Stopped {
                    protocol: ProtocolId::Signal
                }
            )),
            "shutdown stops: {events:?}"
        );
        assert!(
            !events.iter().any(|event| matches!(
                event,
                AdapterEvent::AccountEnded {
                    protocol: ProtocolId::Signal
                }
            )),
            "cancel and shutdown do not end the account: {events:?}"
        );
    }

    #[cfg(feature = "signal-local")]
    #[tokio::test]
    async fn shutdown_joins_the_worker_before_stopped() {
        let mut adapter = SignalAdapter::new();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let _ = release_rx.recv();
        });
        let abort = tokio::spawn(async {}).abort_handle();
        adapter.install_worker_for_test(SignalWorker {
            thread: handle,
            abort,
        });
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        adapter.shutdown(&tx);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(200), rx.recv())
                .await
                .is_err(),
            "Stopped waits for the worker"
        );
        release_tx.send(()).expect("release");
        let event = stopped_event(&mut rx).await;
        assert!(matches!(
            event,
            AdapterEvent::Stopped {
                protocol: ProtocolId::Signal
            }
        ));
    }

    #[cfg(feature = "signal-local")]
    #[tokio::test]
    async fn cancel_joins_the_linking_worker_before_it_returns() {
        let mut adapter = SignalAdapter::new();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let _ = release_rx.recv();
        });
        let abort = tokio::spawn(async {}).abort_handle();
        adapter.install_worker_for_test(SignalWorker {
            thread: handle,
            abort,
        });
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        adapter.cancel_link(&tx).expect("cancel");
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(200), rx.recv())
                .await
                .is_err(),
            "Cancel status waits for the linking worker"
        );
        release_tx.send(()).expect("release");
        let event = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
            .await
            .expect("status in time")
            .expect("channel open");
        assert!(matches!(
            event,
            AdapterEvent::Account {
                protocol: ProtocolId::Signal,
                state: AccountState::Unlinked,
            }
        ));
    }

    /// The `thinwire-signal` thread must name its stack. The default is 2 MiB.
    #[test]
    fn the_signal_worker_thread_sets_its_stack_size() {
        let src = include_str!("mod.rs");
        assert!(
            src.contains(".stack_size(WORKER_STACK)"),
            "the thinwire-signal thread must set WORKER_STACK"
        );
    }

    /// Build the worker future on the worker stack, and run open and view there.
    ///
    /// A stack overflow aborts the process, so this test fails the run when
    /// the debug future does not fit `WORKER_STACK`. A full linked Presage
    /// session is not available here. The future value is the part this
    /// thread has to build before the task stores it on the heap.
    #[cfg(feature = "signal-local")]
    #[test]
    fn the_worker_open_and_view_path_fits_the_worker_stack() {
        fn size_of_run<F, Fut>(_: F) -> usize
        where
            F: Fn(
                std::sync::Arc<live::Session>,
                u64,
                std::sync::Arc<tokio::sync::Notify>,
                thinwire_protocol::EventTx,
                bool,
            ) -> Fut,
            Fut: std::future::Future,
        {
            std::mem::size_of::<Fut>()
        }

        let (tx, rx) = std::sync::mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("thinwire-signal".into())
            .stack_size(WORKER_STACK)
            .spawn(move || {
                let (events, mut event_rx) = unbounded_channel();
                let mut adapter = SignalAdapter::new();
                adapter
                    .handle(
                        AdapterCommand::OpenChat {
                            protocol: ProtocolId::Signal,
                            conversation_id: "chat-1".into(),
                        },
                        &events,
                    )
                    .expect("open");
                adapter.view_chat(Some("chat-1"), &events);
                adapter.view_chat(None, &events);
                let _ = event_rx.try_recv();

                let size = size_of_run(live::run);
                let session = std::sync::Arc::new(live::Session::new());
                let wake = std::sync::Arc::new(tokio::sync::Notify::new());
                let (task_events, _task_rx) = unbounded_channel();
                drop(live::run(session, 1, wake, task_events, true));
                tx.send(size).expect("size");
            })
            .expect("worker thread");
        thread
            .join()
            .expect("the worker stack holds the open and view path");
        let size = rx.recv().expect("size");
        assert!(
            size < WORKER_STACK / 2,
            "the worker future is {size} bytes; raise WORKER_STACK"
        );
        println!("worker future {size} bytes; worker stack {WORKER_STACK} bytes");
    }
}

#[cfg(test)]
async fn stopped_event(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<thinwire_protocol::AdapterEvent>,
) -> thinwire_protocol::AdapterEvent {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        let event = tokio::time::timeout_at(deadline, rx.recv())
            .await
            .expect("Stopped in time")
            .expect("channel open");
        if matches!(event, thinwire_protocol::AdapterEvent::Stopped { .. }) {
            return event;
        }
    }
}

#[cfg(test)]
mod shutdown_tests {
    use std::time::{Duration, Instant};

    use super::SignalWorker;
    use super::finish_worker;

    #[tokio::test]
    async fn missed_deadline_aborts_the_task_then_the_thread_ends() {
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime");
            let local = tokio::task::LocalSet::new();
            local.block_on(&runtime, async move {
                let task = tokio::task::spawn_local(std::future::pending::<()>());
                ready_tx.send(task.abort_handle()).expect("abort handle");
                let _ = task.await;
            });
        });
        let abort = ready_rx.recv().expect("worker started");
        let started = Instant::now();
        finish_worker(SignalWorker { thread, abort }, Duration::from_millis(30));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "abort must end the worker; Stopped waits for that"
        );
    }
}
