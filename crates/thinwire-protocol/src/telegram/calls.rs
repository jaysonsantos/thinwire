//! The calls of one Telegram session (ADR 0020).
//!
//! TDLib has the signals of a call, and the helper program
//! `thinwire-telegram-calls-helper` has its media: it opens the microphone
//! and the speaker, so no sound comes here. The pictures go between the
//! [`CallBus`] of the app and the [`PictureLink`] of the helper. [`run`] is one task that
//! owns every call of the session. The worker of TDLib only queues an
//! [`Input`], so it never waits for a call.
//!
//! No `Debug` and no log line has a name, a user id, a key, or an address.

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use thinwire_ipc::{
    CALL_PIPE_VERSION, CallBytes, CallOrder, CallProtocol, CallReport, CallSound, CallStart,
    FrameReader, PictureLink, write_line,
};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::oneshot;
use tokio::time::Instant;

use crate::adapter::{AdapterEvent, EventTx, ProtocolId};
use crate::call::{CallBus, CallEnd, CallHub, CallMedia, CallPacket, CallPhase, CallUpdate};
use crate::helper::{HelperLauncher, HelperOutput, HelperProcess, ProcessLauncher};

/// The file name of the helper, without `.exe`.
pub const TELEGRAM_CALLS_HELPER_PROGRAM: &str = "thinwire-telegram-calls-helper";

/// The helper must say hello in this time.
const HELLO_LIMIT: Duration = Duration::from_secs(10);
/// The helper ends in this time after `Stop`, or it is killed.
const STOP_LIMIT: Duration = Duration::from_secs(4);
/// The media of an answered call connects in this time.
const CONNECT_LIMIT: Duration = Duration::from_secs(30);
/// Longest log line of the helper.
const MAX_LOG_LINE: u64 = 4096;
/// Signals that wait for the helper of a call.
const MAX_EARLY_SIGNALS: usize = 256;
/// TDLib gives this error code for an outgoing call that nobody took.
const NO_ANSWER_CODE: i32 = 4_005_000;

const NO_CALL_HERE: &str = "This Telegram chat cannot take a call.";
const NO_HELPER: &str = "The Telegram call helper did not start.";
const ONE_CALL: &str = "Another call runs. End it first.";
const NO_SOUND: &str = "The microphone or the speaker of the call did not open.";
const NOT_CALLED: &str = "Telegram did not start the call.";

/// The parts that the app gives for the calls of Telegram.
#[derive(Clone)]
pub struct TelegramCalls {
    launcher: Arc<dyn HelperLauncher>,
    hub: Option<CallHub>,
    /// The bus of the account that has these parts.
    bus: Option<Arc<CallBus>>,
}

impl TelegramCalls {
    /// Use the helper program next to the app.
    #[must_use]
    pub fn new() -> Self {
        let launcher = ProcessLauncher::new(TELEGRAM_CALLS_HELPER_PROGRAM, None);
        Self::with_launcher(Arc::new(launcher))
    }

    #[must_use]
    pub fn with_launcher(launcher: Arc<dyn HelperLauncher>) -> Self {
        Self {
            launcher,
            hub: None,
            bus: None,
        }
    }

    /// The app shows pictures and has a camera: the calls have video too.
    #[must_use]
    pub fn with_pictures(mut self, hub: CallHub) -> Self {
        self.hub = Some(hub);
        self
    }

    /// The calls can have video.
    #[must_use]
    pub const fn has_pictures(&self) -> bool {
        self.hub.is_some()
    }

    /// The parts for one account.
    pub(crate) fn for_account(mut self, account: ProtocolId) -> Self {
        self.bus = self.hub.as_ref().map(|hub| hub.bus(account));
        self
    }

    /// The helper program exists.
    #[must_use]
    pub fn installed(&self) -> bool {
        self.launcher.installed()
    }
}

impl Default for TelegramCalls {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for TelegramCalls {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TelegramCalls")
    }
}

/// The requests of a call to TDLib. `false`: TDLib refused.
pub(super) trait CallService: Send + Sync + 'static {
    fn create(
        &self,
        user: i64,
        protocol: CallProtocol,
        video: bool,
    ) -> impl Future<Output = bool> + Send;
    fn accept(&self, call: i32, protocol: CallProtocol) -> impl Future<Output = bool> + Send;
    fn signal(&self, call: i32, data: CallBytes) -> impl Future<Output = ()> + Send;
    fn discard(
        &self,
        call: i32,
        broken: bool,
        seconds: i32,
        video: bool,
    ) -> impl Future<Output = ()> + Send;
}

/// `updateCall`, in the words of this module.
pub(super) struct ServiceCall {
    pub(super) id: i32,
    pub(super) user: i64,
    pub(super) title: String,
    pub(super) outbound: bool,
    pub(super) video: bool,
    pub(super) state: ServiceState,
}

pub(super) enum ServiceState {
    /// `rings`: a device of the other person has the call.
    Pending {
        rings: bool,
    },
    ExchangingKeys,
    Ready(CallStart),
    HangingUp,
    Discarded(Discard),
    /// The code of the error.
    Error(i32),
}

#[derive(Clone, Copy)]
pub(super) enum Discard {
    Unknown,
    Missed,
    Declined,
    Disconnected,
    HungUp,
}

/// What the user does with a call.
#[derive(Clone)]
pub(super) enum CallAction {
    Start {
        conversation_id: String,
        video: bool,
    },
    Answer {
        call: u64,
        video: bool,
    },
    Camera {
        call: u64,
        on: bool,
    },
    End {
        call: u64,
    },
    Mute {
        call: u64,
        muted: bool,
    },
    /// The devices for the call that runs and for the next ones.
    Sound(CallSound),
}

pub(super) enum Input {
    Action(CallAction),
    Update(ServiceCall),
    Signal {
        call: i32,
        data: CallBytes,
    },
    /// The helper number `0` said hello, or it did not start.
    Hello(u64, Option<Helper>),
    Report(u64, CallReport),
    /// The process of this helper ended.
    Gone(u64),
    /// TDLib refused `createCall` or `acceptCall` for this helper.
    Refused(u64),
    /// The media of this helper did not connect in time.
    Late(u64),
    /// The session closes. The sender gets a value when every call ended.
    Close(oneshot::Sender<()>),
}

/// A helper that runs. A drop ends it.
pub(super) struct Helper {
    protocol: CallProtocol,
    orders: UnboundedSender<CallOrder>,
}

/// Why a helper starts.
enum Plan {
    Create { user: i64, video: bool },
    Accept { call: i32 },
}

struct Call {
    user: i64,
    title: String,
    outbound: bool,
    video: bool,
    phase: CallPhase,
    rings: bool,
    muted: bool,
    /// This side sends its camera.
    camera: bool,
    peer_muted: bool,
    peer_camera: bool,
    /// The user answered it here.
    answered: bool,
    since: Option<Instant>,
}

/// The one helper of the session, from its start to the end of its call.
struct Line {
    number: u64,
    plan: Plan,
    helper: Option<Helper>,
    /// The call has the helper.
    call: Option<i32>,
    started: bool,
    early: Vec<CallBytes>,
    pictures: Option<Pictures>,
}

/// The pictures of the call that runs. A drop stops the camera of the app.
struct Pictures {
    link: Arc<PictureLink>,
    bus: Arc<CallBus>,
    camera: tokio::task::AbortHandle,
}

impl Drop for Pictures {
    fn drop(&mut self) {
        self.camera.abort();
        self.bus.clear();
    }
}

impl Pictures {
    fn open(id: i32, bus: &Arc<CallBus>, helper: &Helper) -> Option<(Self, std::path::PathBuf)> {
        let (link, path) = PictureLink::create()
            .inspect_err(|error| tracing::warn!(kind = ?error.kind(), "no pictures in this call"))
            .ok()?;
        let link = Arc::new(link);
        bus.clear();
        // The process ends when the last sender goes, so this task has none
        // that counts.
        let orders = helper.orders.downgrade();
        let (from, to) = (Arc::clone(bus), Arc::clone(&link));
        let camera = tokio::spawn(async move {
            loop {
                let packet = from.to_service.next().await;
                let CallMedia::Picture(picture) = packet.media else {
                    continue;
                };
                if packet.call != call_number(id) {
                    continue;
                }
                let (width, height) = (picture.width, picture.height);
                if let Ok(number) = to.write(width, height, picture.turns, &picture.data) {
                    let Some(orders) = orders.upgrade() else {
                        return;
                    };
                    let _ = orders.send(CallOrder::Picture(number));
                }
            }
        });
        let pictures = Self {
            link,
            bus: Arc::clone(bus),
            camera: camera.abort_handle(),
        };
        Some((pictures, path))
    }
}

struct Desk<S> {
    service: Arc<S>,
    parts: Option<TelegramCalls>,
    sound: CallSound,
    /// The signals of the helper, for one task that keeps their order.
    signals: UnboundedSender<(i32, CallBytes)>,
    events: EventTx,
    inputs: UnboundedSender<Input>,
    calls: HashMap<i32, Call>,
    media: Option<Line>,
    helpers: u64,
}

/// Start the task of the calls. With no `parts`, the app has no devices for
/// a call: a call that comes is only told.
pub(super) fn open<S: CallService>(
    service: S,
    parts: Option<TelegramCalls>,
    events: EventTx,
) -> UnboundedSender<Input> {
    let (inputs, inbox) = unbounded_channel();
    // The desk has a sender of its own, so the task ends with `Close`.
    let service = Arc::new(service);
    let (signals, mut waiting) = unbounded_channel();
    let sender = Arc::clone(&service);
    tokio::spawn(async move {
        while let Some((call, data)) = waiting.recv().await {
            sender.signal(call, data).await;
        }
    });
    let desk = Desk {
        service,
        parts,
        sound: CallSound::default(),
        signals,
        events,
        inputs: inputs.clone(),
        calls: HashMap::new(),
        media: None,
        helpers: 0,
    };
    tokio::spawn(run(desk, inbox));
    inputs
}

async fn run<S: CallService>(mut desk: Desk<S>, mut inbox: UnboundedReceiver<Input>) {
    while let Some(input) = inbox.recv().await {
        if let Input::Close(done) = input {
            desk.close().await;
            let _ = done.send(());
            return;
        }
        desk.take(input);
    }
}

impl<S: CallService> Desk<S> {
    fn take(&mut self, input: Input) {
        match input {
            Input::Action(action) => self.act(action),
            Input::Update(update) => self.update(update),
            Input::Signal { call, data } => self.signal(call, data),
            Input::Hello(number, helper) => self.hello(number, helper),
            Input::Report(number, report) => self.report(number, report),
            Input::Gone(number) | Input::Late(number) => {
                let connecting = |line: &Line| {
                    line.call
                        .and_then(|id| self.calls.get(&id))
                        .is_none_or(|call| call.phase != CallPhase::Active)
                };
                let late = matches!(input, Input::Late(_));
                if self
                    .media
                    .as_ref()
                    .is_some_and(|line| line.number == number && (!late || connecting(line)))
                {
                    self.broken();
                }
            }
            Input::Refused(number) => {
                if let Some(line) = self.media.take_if(|line| line.number == number) {
                    match line.plan {
                        Plan::Create { .. } => self.failed(NOT_CALLED),
                        Plan::Accept { call } => self.end(call, CallEnd::Failed),
                    }
                }
            }
            Input::Close(_) => {}
        }
    }

    fn act(&mut self, action: CallAction) {
        match action {
            CallAction::Start {
                conversation_id,
                video,
            } => {
                // The chat with a person has the id of that person. A
                // secret chat and a group have a negative id.
                let user = super::inbox::parse_telegram_chat_id(&conversation_id);
                match user.filter(|user| *user > 0) {
                    None => self.failed(NO_CALL_HERE),
                    Some(_) if self.media.is_some() => self.failed(ONE_CALL),
                    Some(user) => self.launch(Plan::Create { user, video }),
                }
            }
            CallAction::Answer { call, video } => {
                let Some(id) = number(call) else { return };
                let busy = self.media.is_some();
                let Some(call) = self.calls.get_mut(&id) else {
                    return;
                };
                if call.outbound || call.phase != CallPhase::Ringing {
                    return;
                }
                if busy {
                    self.failed(ONE_CALL);
                    return;
                }
                call.answered = true;
                call.camera = video && self.parts.as_ref().is_some_and(TelegramCalls::has_pictures);
                call.phase = CallPhase::Connecting;
                self.tell(id);
                self.launch(Plan::Accept { call: id });
            }
            CallAction::End { call } => {
                if let Some(id) = number(call) {
                    self.discard(id, false);
                }
            }
            CallAction::Mute { call, muted } => {
                let Some(id) = number(call) else { return };
                let Some(state) = self.calls.get_mut(&id) else {
                    return;
                };
                state.muted = muted;
                self.order(id, CallOrder::Muted(muted));
                self.tell(id);
            }
            CallAction::Camera { call, on } => {
                let Some(id) = number(call) else { return };
                let on = on && self.parts.as_ref().is_some_and(TelegramCalls::has_pictures);
                let Some(state) = self.calls.get_mut(&id) else {
                    return;
                };
                state.camera = on;
                self.order(id, CallOrder::Camera(on));
                self.tell(id);
            }
            CallAction::Sound(sound) => {
                if self.sound != sound {
                    self.sound = sound.clone();
                    if let Some(id) = self.media.as_ref().and_then(|line| line.call) {
                        self.order(id, CallOrder::Sound(sound));
                    }
                }
            }
        }
    }

    fn update(&mut self, update: ServiceCall) {
        let id = update.id;
        let first = !self.calls.contains_key(&id);
        // A state after the end of a call here has nothing to show.
        let begins = matches!(update.state, ServiceState::Pending { .. });
        if first && !begins {
            return;
        }
        let pictures = self.parts.as_ref().is_some_and(TelegramCalls::has_pictures);
        let call = self.calls.entry(id).or_insert_with(|| Call {
            user: update.user,
            title: update.title,
            outbound: update.outbound,
            video: update.video,
            phase: if update.outbound {
                CallPhase::Calling
            } else {
                CallPhase::Ringing
            },
            rings: false,
            muted: false,
            camera: update.outbound && update.video && pictures,
            peer_muted: false,
            peer_camera: false,
            answered: false,
            since: None,
        });
        let (outbound, answered) = (call.outbound, call.answered);
        match update.state {
            ServiceState::Pending { rings } => {
                let news = first || call.rings != rings;
                call.rings = rings;
                if outbound && first {
                    self.adopt(id, update.user);
                }
                if news {
                    self.tell(id);
                }
            }
            ServiceState::ExchangingKeys => {
                if (outbound || answered) && call.phase != CallPhase::Active {
                    call.phase = CallPhase::Connecting;
                    self.tell(id);
                }
            }
            ServiceState::Ready(start) => {
                call.phase = CallPhase::Connecting;
                self.tell(id);
                self.start(id, start);
            }
            ServiceState::HangingUp => {}
            ServiceState::Discarded(reason) => {
                let end = match reason {
                    Discard::Missed if outbound => CallEnd::NoAnswer,
                    Discard::Missed => CallEnd::Missed,
                    Discard::Declined if outbound => CallEnd::Declined,
                    Discard::Disconnected => CallEnd::Failed,
                    _ if !outbound && !answered => CallEnd::Elsewhere,
                    Discard::Declined => CallEnd::Declined,
                    Discard::HungUp | Discard::Unknown => CallEnd::HungUp,
                };
                self.end(id, end);
            }
            ServiceState::Error(code) => {
                tracing::warn!(code, "a telegram call ended with an error");
                let end = if outbound && code == NO_ANSWER_CODE {
                    CallEnd::NoAnswer
                } else {
                    CallEnd::Failed
                };
                self.end(id, end);
            }
        }
    }

    /// The outgoing call that `createCall` made gets the helper that waits.
    fn adopt(&mut self, id: i32, to: i64) {
        if let Some(line) = &mut self.media
            && line.call.is_none()
            && matches!(line.plan, Plan::Create { user, .. } if user == to)
        {
            line.call = Some(id);
        }
    }

    fn launch(&mut self, plan: Plan) {
        self.helpers += 1;
        let number = self.helpers;
        let call = match plan {
            Plan::Accept { call } => Some(call),
            Plan::Create { .. } => None,
        };
        self.media = Some(Line {
            number,
            plan,
            helper: None,
            call,
            started: false,
            early: Vec::new(),
            pictures: None,
        });
        let inputs = self.inputs.clone();
        let parts = self.parts.clone();
        tokio::spawn(async move {
            let helper = match parts {
                Some(parts) => start_helper(number, &parts, &inputs).await,
                None => None,
            };
            let _ = inputs.send(Input::Hello(number, helper));
        });
    }

    fn hello(&mut self, number: u64, helper: Option<Helper>) {
        // The user ended the call before the helper was there: the drop of
        // `helper` ends the process.
        let Some(line) = self.media.as_mut().filter(|line| line.number == number) else {
            return;
        };
        let Some(helper) = helper else {
            let call = line.call;
            self.media = None;
            self.failed(NO_HELPER);
            // The call still rings on the other devices of the user.
            if let Some(id) = call {
                self.end(id, CallEnd::Failed);
            }
            return;
        };
        let protocol = helper.protocol.clone();
        line.helper = Some(helper);
        let (service, inputs) = (Arc::clone(&self.service), self.inputs.clone());
        let (create, accept) = match line.plan {
            Plan::Create { user, video } => (Some((user, video)), None),
            Plan::Accept { call } => (None, Some(call)),
        };
        tokio::spawn(async move {
            let taken = if let Some((user, video)) = create {
                service.create(user, protocol, video).await
            } else if let Some(call) = accept {
                service.accept(call, protocol).await
            } else {
                false
            };
            if !taken {
                let _ = inputs.send(Input::Refused(number));
            }
        });
    }

    fn start(&mut self, id: i32, mut start: CallStart) {
        start.sound = self.sound.clone();
        let (muted, camera) = self
            .calls
            .get(&id)
            .map_or((false, false), |call| (call.muted, call.camera));
        let bus = self.parts.as_ref().and_then(|parts| parts.bus.clone());
        let Some(line) = self
            .media
            .as_mut()
            .filter(|line| line.call == Some(id) && !line.started)
        else {
            return;
        };
        let Some(helper) = &line.helper else {
            return;
        };
        line.started = true;
        if let Some((pictures, path)) = bus.and_then(|bus| Pictures::open(id, &bus, helper)) {
            line.pictures = Some(pictures);
            start.pictures = Some(path);
        }
        let _ = helper.orders.send(CallOrder::Start(start));
        for data in line.early.drain(..) {
            let _ = helper.orders.send(CallOrder::Signal(data));
        }
        if muted {
            let _ = helper.orders.send(CallOrder::Muted(true));
        }
        if camera {
            let _ = helper.orders.send(CallOrder::Camera(true));
        }
        let (inputs, number) = (self.inputs.clone(), line.number);
        tokio::spawn(async move {
            tokio::time::sleep(CONNECT_LIMIT).await;
            let _ = inputs.send(Input::Late(number));
        });
    }

    fn signal(&mut self, id: i32, data: CallBytes) {
        if let Some(line) = &mut self.media
            && line.call == Some(id)
            && !line.started
        {
            // The parameters of the call can come after the first signal.
            if line.early.len() < MAX_EARLY_SIGNALS {
                line.early.push(data);
            }
            return;
        }
        self.order(id, CallOrder::Signal(data));
    }

    fn order(&self, id: i32, order: CallOrder) {
        if let Some(line) = &self.media
            && line.call == Some(id)
            && line.started
            && let Some(helper) = &line.helper
        {
            let _ = helper.orders.send(order);
        }
    }

    fn report(&mut self, number: u64, report: CallReport) {
        let Some(line) = self.media.as_ref().filter(|line| line.number == number) else {
            return;
        };
        let Some(id) = line.call else {
            return;
        };
        if let CallReport::Picture(number) = report {
            if let Some(pictures) = &line.pictures
                && let Some(picture) = pictures.link.read(number)
            {
                pictures.bus.from_service.push(CallPacket {
                    call: call_number(id),
                    media: CallMedia::Picture(picture),
                });
            }
            return;
        }
        let Some(call) = self.calls.get_mut(&id) else {
            return;
        };
        match report {
            CallReport::Hello { .. } | CallReport::Picture(_) => {}
            CallReport::Signal(data) => {
                let _ = self.signals.send((id, data));
            }
            CallReport::Connected => {
                call.since.get_or_insert_with(Instant::now);
                call.phase = CallPhase::Active;
                tracing::info!("the media of a telegram call is connected");
                self.tell(id);
            }
            CallReport::Failed => self.broken(),
            CallReport::NoSound => self.failed(NO_SOUND),
            CallReport::PeerMuted(muted) => {
                call.peer_muted = muted;
                self.tell(id);
            }
            CallReport::PeerCamera(on) => {
                call.peer_camera = on;
                self.tell(id);
            }
        }
    }

    /// The helper of the call broke.
    fn broken(&mut self) {
        tracing::warn!("the media of a telegram call failed");
        match self.media.as_ref().and_then(|line| line.call) {
            Some(id) => self.discard(id, true),
            None => {
                self.media = None;
                self.failed(NO_HELPER);
            }
        }
    }

    /// End a call from this side.
    fn discard(&mut self, id: i32, broken: bool) {
        let Some(request) = self.discard_request(id, broken) else {
            return;
        };
        tokio::spawn(request);
        let end = if broken {
            CallEnd::Failed
        } else {
            CallEnd::HungUp
        };
        self.end(id, end);
    }

    fn discard_request(&self, id: i32, broken: bool) -> Option<impl Future<Output = ()> + use<S>> {
        let call = self.calls.get(&id)?;
        let seconds = call.since.map_or(0, |since| since.elapsed().as_secs());
        let seconds = i32::try_from(seconds).unwrap_or(i32::MAX);
        let (service, video) = (Arc::clone(&self.service), call.video);
        Some(async move { service.discard(id, broken, seconds, video).await })
    }

    /// The call is over. Its helper goes with it.
    fn end(&mut self, id: i32, end: CallEnd) {
        let Some(mut call) = self.calls.remove(&id) else {
            return;
        };
        self.media.take_if(|line| line.call == Some(id));
        call.phase = CallPhase::Ended(end);
        self.send(id, &call);
    }

    /// End every call that runs here, and wait for TDLib. A call that rings
    /// goes on ringing on the other devices.
    async fn close(&mut self) {
        let running: Vec<i32> = self
            .calls
            .iter()
            .filter(|(_, call)| call.outbound || call.answered)
            .map(|(id, _)| *id)
            .collect();
        for id in running {
            if let Some(request) = self.discard_request(id, false) {
                request.await;
            }
            self.end(id, CallEnd::HungUp);
        }
        self.media = None;
    }

    fn tell(&self, id: i32) {
        if let Some(call) = self.calls.get(&id) {
            self.send(id, call);
        }
    }

    fn send(&self, id: i32, call: &Call) {
        let _ = self.events.send(AdapterEvent::Call {
            protocol: ProtocolId::Telegram,
            update: CallUpdate {
                call: call_number(id),
                conversation_id: super::inbox::conversation_id(call.user),
                title: call.title.clone(),
                outbound: call.outbound,
                video: call.video,
                phase: call.phase,
                muted: call.muted,
                camera: call.camera,
                peer_muted: call.peer_muted,
                peer_camera: call.peer_camera,
                video_asked: false,
                rings: call.rings,
            },
        });
    }

    fn failed(&self, detail: &str) {
        crate::adapter::emit_command_failed(&self.events, ProtocolId::Telegram, None, detail);
    }
}

fn number(call: u64) -> Option<i32> {
    i32::try_from(call).ok()
}

/// TDLib counts its calls from 1.
fn call_number(id: i32) -> u64 {
    u64::try_from(id).unwrap_or(0)
}

/// Start the helper and read its hello. `None`: it did not start.
async fn start_helper(
    number: u64,
    parts: &TelegramCalls,
    inputs: &UnboundedSender<Input>,
) -> Option<Helper> {
    let process = parts
        .launcher
        .launch()
        .inspect_err(|error| tracing::warn!(%error, "the telegram call helper did not start"))
        .ok()?;
    let HelperProcess {
        mut stdin,
        stdout,
        stderr,
        exited,
        kill,
        ..
    } = process;
    if let Some(stderr) = stderr {
        tokio::spawn(log_stderr(stderr));
    }
    let mut lines = FrameReader::new(BufReader::new(stdout));
    let first = tokio::time::timeout(HELLO_LIMIT, lines.next()).await;
    let Ok(Ok(Some(CallReport::Hello { version, protocol }))) = first else {
        tracing::warn!("the telegram call helper said no hello");
        return None;
    };
    if version != CALL_PIPE_VERSION {
        tracing::warn!(version, "the telegram call helper has another version");
        return None;
    }
    let inputs = inputs.clone();
    tokio::spawn(async move {
        loop {
            match lines.next().await {
                Ok(Some(report)) => {
                    let _ = inputs.send(Input::Report(number, report));
                }
                Ok(None) => break,
                Err(error) => {
                    tracing::warn!(%error, "the telegram call helper sent a bad line");
                    break;
                }
            }
        }
        let _ = inputs.send(Input::Gone(number));
    });
    let (orders, mut inbox) = unbounded_channel();
    tokio::spawn(async move {
        // The channel ends when the [`Helper`] is dropped.
        while let Some(order) = inbox.recv().await {
            if write_line(&mut stdin, &order).await.is_err() {
                break;
            }
        }
        let _ = tokio::time::timeout(STOP_LIMIT, async {
            let _ = write_line(&mut stdin, &CallOrder::Stop).await;
            let _ = exited.await;
        })
        .await;
        // A dropped sender kills a process that still runs.
        drop(kill);
    });
    Some(Helper { protocol, orders })
}

/// The helper logs lines of thinwire code only.
async fn log_stderr(stderr: HelperOutput) {
    let mut stderr = BufReader::new(stderr);
    loop {
        let mut line = Vec::new();
        match (&mut stderr)
            .take(MAX_LOG_LINE)
            .read_until(b'\n', &mut line)
            .await
        {
            Ok(0) | Err(_) => return,
            Ok(_) => tracing::info!(
                line = %String::from_utf8_lossy(&line).trim_end(),
                "telegram call helper"
            ),
        }
    }
}

#[cfg(test)]
mod tests;
