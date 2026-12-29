// SPDX-License-Identifier: AGPL-3.0-only
//! The calls of the linked device (ADR 0019).
//!
//! [`Calls`] holds the one call of this account and says what it does now
//! in [`AdapterEvent::Call`]. The client sends [`CallNews`] (a person
//! calls, an answer, an end) and, for a call that this computer started or
//! answered, [`CallSignal`]. The sound and the pictures do not come here:
//! the client moves them between the service and the [`CallBus`].
//!
//! Only calls with one person. A group call, and a second call, ring on
//! the other devices of the account only: a refusal from here would end
//! them there too.

use std::any::Any;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use thinwire_protocol::{
    AdapterEvent, CallBus, CallEnd, CallPhase, CallUpdate, EventTx, ProtocolId,
};

use super::session::{ActionFuture, WhatsAppSender};

/// Longest ring of a call in both directions. The service ends a call
/// earlier. This is for an end that never arrived.
const RING_LIMIT: Duration = Duration::from_secs(75);
/// Longest wait of an answered call for its sound.
const CONNECT_LIMIT: Duration = Duration::from_secs(40);

const NO_CALLS: &str = "This build cannot make WhatsApp calls.";
const BUSY: &str = "You are already on a WhatsApp call.";

/// What the service says about a call.
#[derive(Clone, PartialEq, Eq)]
#[cfg_attr(not(feature = "whatsapp-web"), allow(dead_code))]
pub(super) enum CallNews {
    /// A person calls this account.
    Offer(Offer),
    /// A group calls. `jid` is the group, or the caller.
    GroupOffer { jid: String },
    /// A device of the other side got the call of this computer and rings.
    Rings { call_id: String },
    /// The other side answered the call of this computer.
    Answered { call_id: String },
    /// The call is over.
    Ended { call_id: String, end: CallEnd },
    /// The other side ended the call.
    PeerEnded { call_id: String },
    /// A call that ended before an answer, maybe while this computer was
    /// away.
    Missed { call_id: String, jid: String },
}

/// It has the ids of people and of calls.
impl fmt::Debug for CallNews {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Offer(_) => "CallNews(offer)",
            Self::GroupOffer { .. } => "CallNews(group offer)",
            Self::Rings { .. } => "CallNews(rings)",
            Self::Answered { .. } => "CallNews(answered)",
            Self::Ended { .. } => "CallNews(ended)",
            Self::PeerEnded { .. } => "CallNews(ended by the other side)",
            Self::Missed { .. } => "CallNews(missed)",
        })
    }
}

/// An incoming call that can be answered.
#[derive(Clone)]
#[cfg_attr(not(feature = "whatsapp-web"), allow(dead_code))]
pub(super) struct Offer {
    pub(super) call_id: String,
    pub(super) jid: String,
    /// The phone JID of a caller with a LID.
    pub(super) phone: Option<String>,
    pub(super) video: bool,
    /// The value of the client that answers this call.
    pub(super) handle: Arc<dyn Any + Send + Sync>,
}

impl PartialEq for Offer {
    fn eq(&self, other: &Self) -> bool {
        self.call_id == other.call_id && self.jid == other.jid && self.video == other.video
    }
}

impl Eq for Offer {}

/// What a call of this computer reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(feature = "whatsapp-web"), allow(dead_code))]
pub(super) enum CallSignal {
    /// The sound flows.
    Connected,
    PeerMuted(bool),
    PeerCamera(bool),
    /// The other side asks for a video call, or it took that back.
    VideoAsked(bool),
    /// The other side did not take the camera of this computer.
    CameraRefused,
    Ended(CallEnd),
}

/// What the client needs to run one call.
#[cfg_attr(not(feature = "whatsapp-web"), allow(dead_code))]
pub(super) struct CallWires {
    pub(super) number: u64,
    pub(super) bus: Arc<CallBus>,
    pub(super) signals: UnboundedSender<CallSignal>,
}

/// A call that the client runs.
pub(super) trait CallLine: Send + Sync {
    /// The id of the call at the service.
    fn call_id(&self) -> String;
    /// Hang up. The media stops also when the service does not answer.
    fn end(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
    fn set_muted(&self, muted: bool) -> ActionFuture<'_>;
    fn set_camera(&self, on: bool) -> ActionFuture<'_>;
}

pub(super) type CallFuture<'a> =
    Pin<Box<dyn Future<Output = Result<Arc<dyn CallLine>, ()>> + Send + 'a>>;

/// The chat and the name of the other person.
pub(super) struct Peer {
    pub(super) conversation_id: String,
    pub(super) title: String,
}

struct Call {
    update: CallUpdate,
    /// The id at the service. An outgoing call gets it when it started.
    call_id: Option<String>,
    /// The offer of a call that rings here.
    offer: Option<Offer>,
    line: Option<Arc<dyn CallLine>>,
}

#[derive(Default)]
struct State {
    bus: Option<Arc<CallBus>>,
    /// Number of the last call.
    last: u64,
    call: Option<Call>,
    /// The id of the last call that ended here. Its end can come again as
    /// a missed call.
    ended: Option<String>,
}

/// The call of this account. Cheap to clone; all clones share one state.
#[derive(Clone, Default)]
pub(super) struct Calls(Arc<Mutex<State>>);

impl Calls {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The media of the calls goes through `bus`.
    pub(super) fn set_bus(&self, bus: Arc<CallBus>) {
        self.lock().bus = Some(bus);
    }

    /// Apply what the service says. `peer` gives the chat of a JID and its
    /// other JID.
    pub(super) fn news(
        &self,
        news: CallNews,
        peer: impl FnOnce(&str, Option<&str>) -> Peer,
        events: &EventTx,
    ) {
        let mut state = self.lock();
        match news {
            CallNews::Offer(offer) => {
                if state
                    .call
                    .as_ref()
                    .is_some_and(|call| call.call_id.as_deref() == Some(&offer.call_id))
                {
                    return;
                }
                let peer = peer(&offer.jid, offer.phone.as_deref());
                if state.bus.is_none() || state.call.is_some() {
                    notice(
                        events,
                        format!("{} is calling. Answer on your phone.", peer.title),
                    );
                    return;
                }
                state.last += 1;
                let update = CallUpdate {
                    call: state.last,
                    conversation_id: peer.conversation_id,
                    title: peer.title,
                    outbound: false,
                    video: offer.video,
                    phase: CallPhase::Ringing,
                    muted: false,
                    camera: false,
                    peer_muted: false,
                    peer_camera: offer.video,
                    video_asked: false,
                    rings: false,
                };
                emit(events, &update);
                let number = update.call;
                state.call = Some(Call {
                    update,
                    call_id: Some(offer.call_id.clone()),
                    offer: Some(offer),
                    line: None,
                });
                drop(state);
                self.limit(
                    number,
                    RING_LIMIT,
                    CallPhase::Ringing,
                    CallEnd::Missed,
                    events,
                );
            }
            CallNews::GroupOffer { jid } => {
                let peer = peer(&jid, None);
                notice(
                    events,
                    format!("Group call from {}. Answer on your phone.", peer.title),
                );
            }
            CallNews::Rings { call_id } => {
                // The answer can come before the client gave the id.
                if let Some(call) = state.call.as_mut()
                    && call.update.phase == CallPhase::Calling
                    && call.call_id.as_ref().is_none_or(|own| *own == call_id)
                    && !call.update.rings
                {
                    tracing::info!("a whatsapp call rings at the other side");
                    call.update.rings = true;
                    emit(events, &call.update);
                }
            }
            CallNews::Answered { call_id } => {
                if let Some(call) = state.with_id(&call_id)
                    && call.update.phase == CallPhase::Calling
                {
                    call.update.phase = CallPhase::Connecting;
                    emit(events, &call.update);
                    let number = call.update.call;
                    drop(state);
                    self.limit_connect(number, events);
                }
            }
            CallNews::Ended { call_id, end } => {
                if let Some(number) = state.with_id(&call_id).map(|call| call.update.call) {
                    drop(state);
                    self.finish(number, end, events);
                }
            }
            CallNews::PeerEnded { call_id } => {
                let ended = state.with_id(&call_id).map(|call| {
                    let end = match call.update.phase {
                        CallPhase::Ringing => CallEnd::Missed,
                        CallPhase::Calling => CallEnd::NoAnswer,
                        _ => CallEnd::HungUp,
                    };
                    (call.update.call, end)
                });
                if let Some((number, end)) = ended {
                    drop(state);
                    self.finish(number, end, events);
                }
            }
            CallNews::Missed { call_id, jid } => {
                if let Some(number) = state.with_id(&call_id).map(|call| call.update.call) {
                    drop(state);
                    self.finish(number, CallEnd::Missed, events);
                } else if state.ended.as_deref() != Some(&call_id) {
                    let peer = peer(&jid, None);
                    state.ended = Some(call_id);
                    notice(events, format!("Missed call from {}.", peer.title));
                }
            }
        }
    }

    /// Call `jid`. The refusal is a text for the user.
    pub(super) fn start(
        &self,
        sender: Arc<dyn WhatsAppSender>,
        jid: String,
        peer: Peer,
        video: bool,
        events: &EventTx,
    ) -> Result<(), &'static str> {
        let mut state = self.lock();
        let Some(bus) = state.bus.clone() else {
            return Err(NO_CALLS);
        };
        if state.call.is_some() {
            return Err(BUSY);
        }
        state.last += 1;
        let number = state.last;
        let update = CallUpdate {
            call: number,
            conversation_id: peer.conversation_id,
            title: peer.title,
            outbound: true,
            video,
            phase: CallPhase::Calling,
            muted: false,
            camera: video,
            peer_muted: false,
            peer_camera: false,
            video_asked: false,
            rings: false,
        };
        emit(events, &update);
        state.call = Some(Call {
            update,
            call_id: None,
            offer: None,
            line: None,
        });
        drop(state);
        bus.clear();
        let (signals, inbox) = unbounded_channel();
        let wires = CallWires {
            number,
            bus,
            signals,
        };
        let calls = self.clone();
        let events_task = events.clone();
        tokio::spawn(async move {
            let line = sender.start_call(&jid, video, wires).await;
            calls.run(number, line, inbox, &events_task).await;
        });
        self.limit(
            number,
            RING_LIMIT,
            CallPhase::Calling,
            CallEnd::NoAnswer,
            events,
        );
        Ok(())
    }

    /// Answer the call that rings. `camera`: with the camera on.
    pub(super) fn answer(
        &self,
        sender: Arc<dyn WhatsAppSender>,
        number: u64,
        camera: bool,
        events: &EventTx,
    ) {
        let mut state = self.lock();
        let Some(bus) = state.bus.clone() else {
            return;
        };
        let Some(call) = state.numbered(number) else {
            return;
        };
        let Some(offer) = call.offer.take() else {
            return;
        };
        let camera = camera && offer.video;
        call.update.phase = CallPhase::Connecting;
        call.update.camera = camera;
        emit(events, &call.update);
        drop(state);
        bus.clear();
        let (signals, inbox) = unbounded_channel();
        let wires = CallWires {
            number,
            bus,
            signals,
        };
        let calls = self.clone();
        let events_task = events.clone();
        tokio::spawn(async move {
            let line = sender.answer_call(&offer, camera, wires).await;
            calls.run(number, line, inbox, &events_task).await;
        });
        self.limit_connect(number, events);
    }

    /// Decline, cancel, or hang up. `sender` tells the service that the
    /// user declined. With no sender, the call only stops to ring here.
    pub(super) fn end(
        &self,
        sender: Option<Arc<dyn WhatsAppSender>>,
        number: u64,
        events: &EventTx,
    ) {
        let offer = self
            .lock()
            .numbered(number)
            .and_then(|call| call.offer.take());
        let end = if offer.is_some() {
            CallEnd::Declined
        } else {
            CallEnd::HungUp
        };
        self.finish(number, end, events);
        if let (Some(offer), Some(sender)) = (offer, sender) {
            tokio::spawn(async move {
                if sender.reject_call(&offer).await.is_err() {
                    tracing::warn!("whatsapp did not take the decline of a call");
                }
            });
        }
    }

    pub(super) fn set_muted(&self, number: u64, muted: bool, events: &EventTx) {
        self.change(number, events, move |line| async move {
            let taken = line.set_muted(muted).await.is_ok();
            // A mute works here also when the other side does not hear of
            // it. An unmute that failed leaves the call muted.
            move |update: &mut CallUpdate| update.muted = muted || !taken
        });
    }

    pub(super) fn set_camera(&self, number: u64, on: bool, events: &EventTx) {
        let told = events.clone();
        self.change(number, events, move |line| async move {
            let taken = line.set_camera(on).await.is_ok();
            if !taken && on {
                notice(&told, "WhatsApp did not take the camera.".into());
            }
            move |update: &mut CallUpdate| {
                update.camera = on && taken;
                if taken {
                    update.video_asked = false;
                }
            }
        });
    }

    /// Ask the line of the call, then keep and send the new state.
    fn change<F, Asked, Then>(&self, number: u64, events: &EventTx, ask: F)
    where
        F: FnOnce(Arc<dyn CallLine>) -> Asked,
        Asked: Future<Output = Then> + Send + 'static,
        Then: FnOnce(&mut CallUpdate) + Send + 'static,
    {
        let Some(line) = self
            .lock()
            .numbered(number)
            .and_then(|call| call.line.clone())
        else {
            return;
        };
        let calls = self.clone();
        let events = events.clone();
        let asked = ask(line);
        tokio::spawn(async move {
            let then = asked.await;
            calls.update(number, &events, then);
        });
    }

    fn update(&self, number: u64, events: &EventTx, change: impl FnOnce(&mut CallUpdate)) {
        let mut state = self.lock();
        if let Some(call) = state.numbered(number) {
            let before = call.update.clone();
            change(&mut call.update);
            if call.update != before {
                emit(events, &call.update);
            }
        }
    }

    /// Follow a call that the client started or answered, to its end.
    async fn run(
        &self,
        number: u64,
        line: Result<Arc<dyn CallLine>, ()>,
        mut signals: UnboundedReceiver<CallSignal>,
        events: &EventTx,
    ) {
        let Ok(line) = line else {
            self.finish(number, CallEnd::Failed, events);
            return;
        };
        let wanted = {
            let mut state = self.lock();
            match state.numbered(number) {
                Some(call) => {
                    call.call_id = Some(line.call_id());
                    call.line = Some(Arc::clone(&line));
                    true
                }
                None => false,
            }
        };
        if !wanted {
            // The user hung up before the service took the call.
            line.end().await;
            return;
        }
        while let Some(signal) = signals.recv().await {
            match signal {
                CallSignal::Connected => {
                    self.update(number, events, |update| update.phase = CallPhase::Active);
                }
                CallSignal::PeerMuted(muted) => {
                    self.update(number, events, |update| update.peer_muted = muted);
                }
                CallSignal::PeerCamera(on) => self.update(number, events, |update| {
                    update.peer_camera = on;
                    update.video_asked = false;
                }),
                CallSignal::VideoAsked(asked) => {
                    self.update(number, events, |update| update.video_asked = asked);
                }
                CallSignal::CameraRefused => {
                    self.update(number, events, |update| update.camera = false);
                }
                CallSignal::Ended(end) => {
                    self.finish(number, end, events);
                    return;
                }
            }
        }
        self.finish(number, CallEnd::Failed, events);
    }

    /// End the call `number`, if it is not over, and stop its line.
    fn finish(&self, number: u64, end: CallEnd, events: &EventTx) {
        let ended = {
            let mut state = self.lock();
            state.numbered(number).is_some().then(|| state.take(end))
        };
        let Some(Some((update, line))) = ended else {
            return;
        };
        emit(events, &update);
        if let Some(line) = line {
            tokio::spawn(async move { line.end().await });
        }
    }

    /// The link is gone. Returns the end of its call for the app.
    pub(super) fn forget(&self) -> Option<AdapterEvent> {
        let (update, line) = self.lock().take(CallEnd::Failed)?;
        if let (Some(line), Ok(runtime)) = (line, tokio::runtime::Handle::try_current()) {
            runtime.spawn(async move { line.end().await });
        }
        Some(AdapterEvent::Call {
            protocol: ProtocolId::WhatsApp,
            update,
        })
    }

    /// The app closes. Returns the line to hang up. A call that rings
    /// keeps ringing on the phone.
    pub(super) fn close(&self, events: &EventTx) -> Option<Arc<dyn CallLine>> {
        let (update, line) = self.lock().take(CallEnd::HungUp)?;
        emit(events, &update);
        line
    }

    /// End a call that is in `phase` after `limit`.
    fn limit(
        &self,
        number: u64,
        limit: Duration,
        phase: CallPhase,
        end: CallEnd,
        events: &EventTx,
    ) {
        let calls = Arc::downgrade(&self.0);
        let events = events.downgrade();
        tokio::spawn(async move {
            tokio::time::sleep(limit).await;
            let (Some(calls), Some(events)) = (calls.upgrade().map(Calls), events.upgrade()) else {
                return;
            };
            let waits = calls
                .lock()
                .numbered(number)
                .is_some_and(|call| call.update.phase == phase);
            if waits {
                calls.finish(number, end, &events);
            }
        });
    }

    fn limit_connect(&self, number: u64, events: &EventTx) {
        self.limit(
            number,
            CONNECT_LIMIT,
            CallPhase::Connecting,
            CallEnd::Failed,
            events,
        );
    }
}

impl State {
    fn numbered(&mut self, number: u64) -> Option<&mut Call> {
        self.call.as_mut().filter(|call| call.update.call == number)
    }

    fn with_id(&mut self, call_id: &str) -> Option<&mut Call> {
        self.call
            .as_mut()
            .filter(|call| call.call_id.as_deref() == Some(call_id))
    }

    fn take(&mut self, end: CallEnd) -> Option<(CallUpdate, Option<Arc<dyn CallLine>>)> {
        let mut call = self.call.take()?;
        self.ended = call.call_id;
        call.update.phase = CallPhase::Ended(end);
        tracing::info!(?end, rang = call.update.rings, "a whatsapp call ended");
        call.update.camera = false;
        call.update.video_asked = false;
        Some((call.update, call.line))
    }
}

fn emit(events: &EventTx, update: &CallUpdate) {
    let _ = events.send(AdapterEvent::Call {
        protocol: ProtocolId::WhatsApp,
        update: update.clone(),
    });
}

fn notice(events: &EventTx, text: String) {
    let _ = events.send(AdapterEvent::Notice {
        protocol: ProtocolId::WhatsApp,
        text,
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::whatsapp::session::SendFuture;

    /// A client whose calls connect when the test says so.
    #[derive(Default)]
    struct FakeClient {
        refuse: bool,
        wires: Mutex<Vec<CallWires>>,
        log: Arc<Mutex<Vec<String>>>,
    }

    struct FakeLine {
        log: Arc<Mutex<Vec<String>>>,
        refuse: bool,
    }

    impl FakeClient {
        fn line(&self, what: String, wires: CallWires) -> Result<Arc<dyn CallLine>, ()> {
            self.log.lock().expect("log").push(what);
            self.wires.lock().expect("wires").push(wires);
            if self.refuse {
                return Err(());
            }
            Ok(Arc::new(FakeLine {
                log: Arc::clone(&self.log),
                refuse: false,
            }))
        }

        fn log(&self) -> Vec<String> {
            self.log.lock().expect("log").clone()
        }

        fn signal(&self, signal: CallSignal) {
            let wires = self.wires.lock().expect("wires");
            let _ = wires.last().expect("a call").signals.send(signal);
        }
    }

    impl WhatsAppSender for FakeClient {
        fn send_text<'a>(&'a self, _chat_jid: &'a str, _body: &'a str) -> SendFuture<'a> {
            unreachable!("no text in these tests")
        }

        fn start_call<'a>(&'a self, jid: &'a str, video: bool, wires: CallWires) -> CallFuture<'a> {
            Box::pin(async move { self.line(format!("start {jid} {video}"), wires) })
        }

        fn answer_call<'a>(
            &'a self,
            offer: &'a Offer,
            camera: bool,
            wires: CallWires,
        ) -> CallFuture<'a> {
            Box::pin(async move { self.line(format!("answer {} {camera}", offer.call_id), wires) })
        }

        fn reject_call<'a>(&'a self, offer: &'a Offer) -> ActionFuture<'a> {
            self.log
                .lock()
                .expect("log")
                .push(format!("reject {}", offer.call_id));
            Box::pin(async { Ok(()) })
        }
    }

    impl CallLine for FakeLine {
        fn call_id(&self) -> String {
            "OUT".into()
        }

        fn end(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
            self.log.lock().expect("log").push("end".into());
            Box::pin(async {})
        }

        fn set_muted(&self, _muted: bool) -> ActionFuture<'_> {
            let refuse = self.refuse;
            Box::pin(async move { if refuse { Err(()) } else { Ok(()) } })
        }

        fn set_camera(&self, on: bool) -> ActionFuture<'_> {
            self.log.lock().expect("log").push(format!("camera {on}"));
            Box::pin(async { Ok(()) })
        }
    }

    type Rx = UnboundedReceiver<AdapterEvent>;

    fn calls() -> (Calls, EventTx, Rx) {
        let calls = Calls::default();
        calls.set_bus(Arc::default());
        let (tx, rx) = unbounded_channel();
        (calls, tx, rx)
    }

    fn peer(jid: &str, _phone: Option<&str>) -> Peer {
        Peer {
            conversation_id: format!("whatsapp:{jid}"),
            title: "Ada".into(),
        }
    }

    fn offer(call_id: &str, video: bool) -> CallNews {
        CallNews::Offer(Offer {
            call_id: call_id.into(),
            jid: "1@lid".into(),
            phone: None,
            video,
            handle: Arc::new(()),
        })
    }

    async fn next(rx: &mut Rx) -> AdapterEvent {
        tokio::time::timeout(Duration::from_secs(200), rx.recv())
            .await
            .expect("an event in time")
            .expect("open")
    }

    async fn update(rx: &mut Rx) -> CallUpdate {
        match next(rx).await {
            AdapterEvent::Call { update, .. } => update,
            other => panic!("not a call: {other:?}"),
        }
    }

    async fn text(rx: &mut Rx) -> String {
        match next(rx).await {
            AdapterEvent::Notice { text, .. } => text,
            other => panic!("not a notice: {other:?}"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_answered_call_connects_and_ends() {
        let (calls, tx, mut rx) = calls();
        let client = Arc::new(FakeClient::default());
        calls.news(offer("IN", true), peer, &tx);
        let ringing = update(&mut rx).await;
        assert_eq!(ringing.phase, CallPhase::Ringing);
        assert!(ringing.peer_camera && !ringing.camera);
        // The same offer again changes nothing.
        calls.news(offer("IN", true), peer, &tx);
        calls.answer(client.clone(), ringing.call, true, &tx);
        let connecting = update(&mut rx).await;
        assert_eq!(connecting.phase, CallPhase::Connecting);
        assert!(connecting.camera);
        tokio::task::yield_now().await;
        client.signal(CallSignal::Connected);
        assert_eq!(update(&mut rx).await.phase, CallPhase::Active);
        client.signal(CallSignal::PeerMuted(true));
        assert!(update(&mut rx).await.peer_muted);
        calls.set_muted(ringing.call, true, &tx);
        assert!(update(&mut rx).await.muted);
        client.signal(CallSignal::Ended(CallEnd::HungUp));
        assert_eq!(
            update(&mut rx).await.phase,
            CallPhase::Ended(CallEnd::HungUp)
        );
        assert_eq!(client.log()[0], "answer IN true");
    }

    #[tokio::test(start_paused = true)]
    async fn a_decline_tells_the_service() {
        let (calls, tx, mut rx) = calls();
        let client = Arc::new(FakeClient::default());
        calls.news(offer("IN", false), peer, &tx);
        let number = update(&mut rx).await.call;
        calls.end(Some(client.clone()), number, &tx);
        assert_eq!(
            update(&mut rx).await.phase,
            CallPhase::Ended(CallEnd::Declined)
        );
        tokio::task::yield_now().await;
        assert_eq!(client.log(), ["reject IN"]);
    }

    #[tokio::test(start_paused = true)]
    async fn an_outgoing_call_is_answered_or_declined_or_times_out() {
        let (calls, tx, mut rx) = calls();
        let client = Arc::new(FakeClient::default());
        let start = |calls: &Calls| {
            calls.start(
                client.clone(),
                "1@lid".into(),
                peer("1@lid", None),
                true,
                &tx,
            )
        };
        start(&calls).expect("started");
        assert_eq!(update(&mut rx).await.phase, CallPhase::Calling);
        assert_eq!(start(&calls), Err(BUSY));
        tokio::task::yield_now().await;
        let id = || "OUT".to_string();
        // Another call rings: nothing. This one rings on two phones: one
        // update.
        let other = "OTHER".to_string();
        calls.news(CallNews::Rings { call_id: other }, peer, &tx);
        calls.news(CallNews::Rings { call_id: id() }, peer, &tx);
        calls.news(CallNews::Rings { call_id: id() }, peer, &tx);
        let ringing = update(&mut rx).await;
        assert_eq!((ringing.phase, ringing.rings), (CallPhase::Calling, true));
        calls.news(CallNews::Answered { call_id: id() }, peer, &tx);
        assert_eq!(update(&mut rx).await.phase, CallPhase::Connecting);
        let end = CallEnd::Declined;
        calls.news(CallNews::Ended { call_id: id(), end }, peer, &tx);
        assert_eq!(update(&mut rx).await.phase, CallPhase::Ended(end));

        start(&calls).expect("started again");
        assert_eq!(update(&mut rx).await.phase, CallPhase::Calling);
        // Nobody answers.
        assert_eq!(
            update(&mut rx).await.phase,
            CallPhase::Ended(CallEnd::NoAnswer)
        );
        tokio::task::yield_now().await;
        assert_eq!(client.log().last().map(String::as_str), Some("end"));
    }

    /// The user hangs up before the client has the call: the line that
    /// comes later must not stay open.
    #[tokio::test(start_paused = true)]
    async fn a_call_that_the_user_cancels_early_does_not_stay_open() {
        let (calls, tx, mut rx) = calls();
        let client = Arc::new(FakeClient::default());
        calls
            .start(
                client.clone(),
                "1@lid".into(),
                peer("1@lid", None),
                false,
                &tx,
            )
            .expect("started");
        let number = update(&mut rx).await.call;
        calls.end(None, number, &tx);
        assert_eq!(
            update(&mut rx).await.phase,
            CallPhase::Ended(CallEnd::HungUp)
        );
        for _ in 0..5 {
            tokio::task::yield_now().await;
        }
        assert_eq!(client.log(), ["start 1@lid false", "end"]);
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn a_client_that_refuses_fails_the_call() {
        let (calls, tx, mut rx) = calls();
        let client = Arc::new(FakeClient {
            refuse: true,
            ..FakeClient::default()
        });
        calls
            .start(client, "1@lid".into(), peer("1@lid", None), false, &tx)
            .expect("started");
        assert_eq!(update(&mut rx).await.phase, CallPhase::Calling);
        assert_eq!(
            update(&mut rx).await.phase,
            CallPhase::Ended(CallEnd::Failed)
        );
    }

    /// A refusal from here would end a second call on the phone too.
    #[tokio::test(start_paused = true)]
    async fn a_second_call_and_a_group_call_only_give_a_notice() {
        let (calls, tx, mut rx) = calls();
        calls.news(offer("ONE", false), peer, &tx);
        assert_eq!(update(&mut rx).await.phase, CallPhase::Ringing);
        calls.news(offer("TWO", false), peer, &tx);
        assert_eq!(text(&mut rx).await, "Ada is calling. Answer on your phone.");
        let jid = "g@g.us".to_string();
        calls.news(CallNews::GroupOffer { jid }, peer, &tx);
        assert!(text(&mut rx).await.starts_with("Group call from Ada"));
        let jid = "1@lid".to_string();
        let missed = CallNews::Missed {
            call_id: "ONE".into(),
            jid,
        };
        calls.news(missed.clone(), peer, &tx);
        assert_eq!(
            update(&mut rx).await.phase,
            CallPhase::Ended(CallEnd::Missed)
        );
        // The service says it two times.
        calls.news(missed, peer, &tx);
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn a_link_that_ends_hangs_up() {
        let (calls, tx, mut rx) = calls();
        let client = Arc::new(FakeClient::default());
        calls
            .start(
                client.clone(),
                "1@lid".into(),
                peer("1@lid", None),
                false,
                &tx,
            )
            .expect("started");
        let _ = update(&mut rx).await;
        tokio::task::yield_now().await;
        assert!(matches!(
            calls.forget(),
            Some(AdapterEvent::Call { update, .. })
                if update.phase == CallPhase::Ended(CallEnd::Failed)
        ));
        tokio::task::yield_now().await;
        assert_eq!(client.log().last().map(String::as_str), Some("end"));
        assert!(calls.forget().is_none());
    }

    #[test]
    fn the_news_show_no_user_data() {
        let shown = format!("{:?}", offer("IN", true));
        assert_eq!(shown, "CallNews(offer)");
    }
}
