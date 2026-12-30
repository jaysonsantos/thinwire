use std::sync::Mutex;

use super::*;

const ADA: &str = "telegram:42";

#[derive(Debug, PartialEq, Eq, Clone)]
enum Asked {
    Create(i64),
    Accept(i32),
    Signal(i32, Vec<u8>),
    Discard { call: i32, broken: bool },
}

/// A TDLib that takes or refuses every request and keeps them.
#[derive(Clone)]
struct FakeService {
    asked: UnboundedSender<Asked>,
    takes: bool,
}

impl CallService for FakeService {
    async fn create(&self, user: i64, protocol: CallProtocol, _: bool) -> bool {
        assert_eq!(protocol.library_versions, ["9.0.0"]);
        let _ = self.asked.send(Asked::Create(user));
        self.takes
    }
    async fn accept(&self, call: i32, _: CallProtocol) -> bool {
        let _ = self.asked.send(Asked::Accept(call));
        self.takes
    }
    async fn signal(&self, call: i32, data: CallBytes) {
        let _ = self.asked.send(Asked::Signal(call, data.0));
    }
    async fn discard(&self, call: i32, broken: bool, _: i32, _: bool) {
        let _ = self.asked.send(Asked::Discard { call, broken });
    }
}

/// The helper side of the pipes of one launch.
struct FakeHelper {
    stdin: FrameReader<BufReader<tokio::io::DuplexStream>>,
    stdout: tokio::io::DuplexStream,
    exited: Option<oneshot::Sender<()>>,
}

impl FakeHelper {
    async fn report(&mut self, report: CallReport) {
        write_line(&mut self.stdout, &report).await.expect("write");
    }
    async fn hello(&mut self, version: u32) {
        let protocol = CallProtocol {
            min_layer: 92,
            max_layer: 92,
            udp_p2p: true,
            udp_reflector: true,
            library_versions: vec!["9.0.0".into()],
        };
        self.report(CallReport::Hello { version, protocol }).await;
    }
    /// The start of the call, and its pictures.
    async fn start(&mut self) -> PictureLink {
        let CallOrder::Start(mut start) = self.next().await else {
            panic!("no start");
        };
        let path = start.pictures.take().expect("pictures");
        assert_eq!(start, ready());
        PictureLink::open(&path).expect("open")
    }
    async fn next(&mut self) -> CallOrder {
        soon(self.stdin.next()).await.expect("line").expect("open")
    }
}

struct FakeLauncher(Mutex<Option<UnboundedSender<FakeHelper>>>);

impl HelperLauncher for FakeLauncher {
    fn installed(&self) -> bool {
        true
    }
    fn launch(&self) -> std::io::Result<HelperProcess> {
        let launched = self.0.lock().expect("launcher").clone();
        let launched = launched.ok_or(std::io::ErrorKind::NotFound)?;
        let (stdin, helper_stdin) = tokio::io::duplex(1 << 16);
        let (helper_stdout, stdout) = tokio::io::duplex(1 << 16);
        let (exited_tx, exited) = oneshot::channel();
        let (kill, _) = oneshot::channel();
        let _ = launched.send(FakeHelper {
            stdin: FrameReader::new(BufReader::new(helper_stdin)),
            stdout: helper_stdout,
            exited: Some(exited_tx),
        });
        Ok(HelperProcess {
            stdin: Box::new(stdin),
            stdout: Box::new(stdout),
            stderr: None,
            exited,
            kill,
            pid: None,
        })
    }
}

async fn soon<T>(what: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(5), what)
        .await
        .expect("in time")
}

struct Lab {
    desk: UnboundedSender<Input>,
    asked: UnboundedReceiver<Asked>,
    events: UnboundedReceiver<AdapterEvent>,
    helpers: UnboundedReceiver<FakeHelper>,
    hub: CallHub,
}

impl Lab {
    fn new(takes: bool, starts: bool) -> Self {
        let (asked_tx, asked) = unbounded_channel();
        let (events_tx, events) = unbounded_channel();
        let (helpers_tx, helpers) = unbounded_channel();
        let launcher = FakeLauncher(Mutex::new(starts.then_some(helpers_tx)));

        let hub = CallHub::default();
        let calls = TelegramCalls::with_launcher(Arc::new(launcher))
            .with_pictures(hub.clone())
            .for_account(ProtocolId::Telegram);
        let service = FakeService {
            asked: asked_tx,
            takes,
        };

        Self {
            desk: open(service, Some(calls), events_tx),
            asked,
            events,
            helpers,
            hub,
        }
    }

    fn act(&self, action: CallAction) {
        self.input(Input::Action(action));
    }
    fn input(&self, input: Input) {
        assert!(self.desk.send(input).is_ok());
    }
    fn update(&self, outbound: bool, state: ServiceState) {
        self.input(Input::Update(ServiceCall {
            id: 7,
            user: 42,
            title: "Ada".into(),
            outbound,
            video: false,
            state,
        }));
    }
    async fn call(&mut self) -> CallUpdate {
        match soon(self.events.recv()).await.expect("event") {
            AdapterEvent::Call { update, .. } => update,
            other => panic!("{other:?}"),
        }
    }
    async fn phase(&mut self) -> CallPhase {
        self.call().await.phase
    }
    async fn failure(&mut self) -> String {
        match soon(self.events.recv()).await.expect("event") {
            AdapterEvent::CommandFailed { detail, .. } => detail,
            other => panic!("{other:?}"),
        }
    }
    async fn asked(&mut self) -> Asked {
        soon(self.asked.recv()).await.expect("request")
    }
    async fn helper(&mut self) -> FakeHelper {
        let mut helper = soon(self.helpers.recv()).await.expect("helper");
        helper.hello(CALL_PIPE_VERSION).await;
        helper
    }
    fn start_call(&self) {
        self.act(CallAction::Start {
            conversation_id: ADA.into(),
            video: false,
        });
    }
    /// An outgoing call with connected media.
    async fn talking(&mut self) -> FakeHelper {
        self.start_call();
        let mut helper = self.helper().await;
        assert_eq!(self.asked().await, Asked::Create(42));
        self.update(true, ServiceState::Pending { rings: false });
        assert_eq!(self.phase().await, CallPhase::Calling);
        self.update(true, ServiceState::Ready(ready()));
        assert_eq!(self.phase().await, CallPhase::Connecting);
        helper.start().await;
        helper.report(CallReport::Connected).await;
        assert_eq!(self.phase().await, CallPhase::Active);
        helper
    }
}

fn ready() -> CallStart {
    CallStart {
        outbound: true,
        key: CallBytes(vec![1; 256]),
        servers: Vec::new(),
        versions: vec!["9.0.0".into()],
        p2p: false,
        custom_parameters: String::new(),
        sound: CallSound::default(),
        pictures: None,
    }
}

#[tokio::test]
async fn an_outgoing_call_rings_connects_and_follows_the_user() {
    let mut lab = Lab::new(true, true);
    lab.start_call();
    let mut helper = lab.helper().await;
    assert_eq!(lab.asked().await, Asked::Create(42));
    lab.update(true, ServiceState::Pending { rings: false });
    let first = lab.call().await;
    assert_eq!((first.call, first.rings), (7, false));
    assert_eq!(
        (first.conversation_id.as_str(), &*first.title),
        (ADA, "Ada")
    );
    lab.update(true, ServiceState::Pending { rings: true });
    assert!(lab.call().await.rings);

    // A signal that comes before the parameters waits for them.
    let data = CallBytes(vec![9]);
    lab.input(Input::Signal {
        call: 7,
        data: data.clone(),
    });
    lab.update(true, ServiceState::Ready(ready()));
    assert_eq!(lab.phase().await, CallPhase::Connecting);
    helper.start().await;
    assert_eq!(helper.next().await, CallOrder::Signal(data));
    helper.report(CallReport::Signal(CallBytes(vec![3]))).await;
    assert_eq!(lab.asked().await, Asked::Signal(7, vec![3]));
    helper.report(CallReport::Connected).await;
    assert_eq!(lab.phase().await, CallPhase::Active);

    // The devices of the settings go to the call that runs, one time.
    let sound = CallSound {
        microphone: Some("Headset".into()),
        speaker: None,
    };
    lab.act(CallAction::Sound(sound.clone()));
    lab.act(CallAction::Sound(sound.clone()));
    assert_eq!(helper.next().await, CallOrder::Sound(sound));
    // A device that does not open is told, and the call goes on.
    helper.report(CallReport::NoSound).await;
    assert_eq!(lab.failure().await, NO_SOUND);

    lab.act(CallAction::Mute {
        call: 7,
        muted: true,
    });
    assert!(lab.call().await.muted);
    assert_eq!(helper.next().await, CallOrder::Muted(true));

    lab.act(CallAction::End { call: 7 });
    assert_eq!(lab.phase().await, CallPhase::Ended(CallEnd::HungUp));
    assert_eq!(helper.next().await, CallOrder::Stop);
    let hung_up = Asked::Discard {
        call: 7,
        broken: false,
    };
    assert_eq!(lab.asked().await, hung_up);
    // The late state of TDLib shows nothing, and the next call can start.
    lab.update(true, ServiceState::Discarded(Discard::HungUp));
    lab.start_call();
    let _helper = lab.helper().await;
    assert_eq!(lab.asked().await, Asked::Create(42));
    assert!(lab.events.try_recv().is_err());
}

#[tokio::test]
async fn an_incoming_call_starts_no_helper_before_the_answer() {
    let mut lab = Lab::new(true, true);
    lab.update(false, ServiceState::Pending { rings: true });
    assert_eq!(lab.phase().await, CallPhase::Ringing);
    assert!(lab.helpers.try_recv().is_err());
    lab.act(CallAction::Answer {
        call: 7,
        video: false,
    });
    assert_eq!(lab.phase().await, CallPhase::Connecting);
    let _helper = lab.helper().await;
    assert_eq!(lab.asked().await, Asked::Accept(7));
}

#[tokio::test]
async fn the_end_of_a_call_says_why() {
    let ends = [
        (true, Discard::Missed, CallEnd::NoAnswer),
        (true, Discard::Declined, CallEnd::Declined),
        (true, Discard::Disconnected, CallEnd::Failed),
        (false, Discard::Missed, CallEnd::Missed),
        // Another device of the user took it or declined it.
        (false, Discard::HungUp, CallEnd::Elsewhere),
        (false, Discard::Declined, CallEnd::Elsewhere),
        (false, Discard::Unknown, CallEnd::Elsewhere),
    ];
    for (outbound, reason, end) in ends {
        let mut lab = Lab::new(true, true);
        lab.update(outbound, ServiceState::Pending { rings: true });
        lab.phase().await;
        lab.update(outbound, ServiceState::Discarded(reason));
        assert_eq!(lab.phase().await, CallPhase::Ended(end));
    }
    let mut lab = Lab::new(true, true);
    lab.update(true, ServiceState::Pending { rings: true });
    lab.phase().await;
    lab.update(true, ServiceState::Error(NO_ANSWER_CODE));
    assert_eq!(lab.phase().await, CallPhase::Ended(CallEnd::NoAnswer));
}

#[tokio::test]
async fn a_helper_that_fails_or_ends_takes_the_call_with_it() {
    let broken = Asked::Discard {
        call: 7,
        broken: true,
    };
    let mut lab = Lab::new(true, true);
    let mut helper = lab.talking().await;
    helper.report(CallReport::Failed).await;
    assert_eq!(lab.phase().await, CallPhase::Ended(CallEnd::Failed));
    assert_eq!(lab.asked().await, broken);

    let mut lab = Lab::new(true, true);
    drop(lab.talking().await);
    assert_eq!(lab.phase().await, CallPhase::Ended(CallEnd::Failed));
    assert_eq!(lab.asked().await, broken);
}

#[tokio::test(start_paused = true)]
async fn media_that_never_connects_ends_the_call_and_connected_media_does_not() {
    let mut lab = Lab::new(true, true);
    lab.start_call();
    let _helper = lab.helper().await;
    lab.asked().await;
    lab.update(true, ServiceState::Pending { rings: true });
    lab.phase().await;
    lab.update(true, ServiceState::Ready(ready()));
    lab.phase().await;
    let end = tokio::time::timeout(CONNECT_LIMIT * 2, lab.events.recv()).await;
    assert!(matches!(
        end,
        Ok(Some(AdapterEvent::Call { update, .. })) if update.phase == CallPhase::Ended(CallEnd::Failed)
    ));

    let mut lab = Lab::new(true, true);
    let _helper = lab.talking().await;
    let end = tokio::time::timeout(CONNECT_LIMIT * 2, lab.events.recv()).await;
    assert!(end.is_err(), "a call that talks goes on");
}

#[tokio::test]
async fn a_call_that_cannot_start_says_so() {
    // No helper program.
    let mut lab = Lab::new(true, false);
    lab.start_call();
    assert_eq!(lab.failure().await, NO_HELPER);
    // Another version of the helper.
    let mut lab = Lab::new(true, true);
    lab.start_call();
    let mut helper = soon(lab.helpers.recv()).await.expect("helper");
    helper.hello(CALL_PIPE_VERSION + 1).await;
    assert_eq!(lab.failure().await, NO_HELPER);
    // TDLib refuses, for example by the privacy of the other person.
    let mut lab = Lab::new(false, true);
    lab.start_call();
    let _helper = lab.helper().await;
    assert_eq!(lab.failure().await, NOT_CALLED);
    // A group and a secret chat.
    lab.act(CallAction::Start {
        conversation_id: "telegram:-100".into(),
        video: false,
    });
    assert_eq!(lab.failure().await, NO_CALL_HERE);
    // The desk is free again.
    lab.start_call();
    let _helper = lab.helper().await;
}

#[tokio::test]
async fn an_answer_without_a_helper_leaves_the_call_to_the_phone() {
    let mut lab = Lab::new(true, false);
    lab.update(false, ServiceState::Pending { rings: true });
    lab.phase().await;
    lab.act(CallAction::Answer {
        call: 7,
        video: false,
    });
    assert_eq!(lab.phase().await, CallPhase::Connecting);
    assert_eq!(lab.failure().await, NO_HELPER);
    assert_eq!(lab.phase().await, CallPhase::Ended(CallEnd::Failed));
    assert!(lab.asked.try_recv().is_err(), "no request ends it there");
}

#[tokio::test]
async fn a_close_ends_the_call_that_runs_and_not_the_one_that_rings() {
    let mut lab = Lab::new(true, true);
    let mut helper = lab.talking().await;
    let (done, closed) = oneshot::channel();
    lab.input(Input::Close(done));
    soon(closed).await.expect("closed");
    assert!(matches!(lab.asked().await, Asked::Discard { call: 7, .. }));
    assert_eq!(helper.next().await, CallOrder::Stop);
    drop(helper.exited.take());

    let mut lab = Lab::new(true, true);
    lab.update(false, ServiceState::Pending { rings: true });
    lab.phase().await;
    let (done, closed) = oneshot::channel();
    lab.input(Input::Close(done));
    soon(closed).await.expect("closed");
    assert!(lab.asked.try_recv().is_err());
}

/// The camera of the app goes to the helper, and the pictures of the other
/// side come back, with no byte of them on the pipe.
#[tokio::test]
async fn a_video_call_carries_its_pictures_beside_the_pipe() {
    let mut lab = Lab::new(true, true);
    lab.act(CallAction::Start {
        conversation_id: ADA.into(),
        video: true,
    });
    let mut helper = lab.helper().await;
    assert_eq!(lab.asked().await, Asked::Create(42));
    lab.input(Input::Update(ServiceCall {
        id: 7,
        user: 42,
        title: "Ada".into(),
        outbound: true,
        video: true,
        state: ServiceState::Pending { rings: true },
    }));
    let first = lab.call().await;
    assert!(first.video && first.camera, "the camera starts by itself");
    lab.update(true, ServiceState::Ready(ready()));
    assert_eq!(lab.phase().await, CallPhase::Connecting);
    let link = helper.start().await;
    assert_eq!(helper.next().await, CallOrder::Camera(true));

    let bus = lab.hub.bus(ProtocolId::Telegram);
    let picture = |level: u8| thinwire_ipc::Picture {
        width: 4,
        height: 2,
        turns: 1,
        data: vec![level; 12],
    };
    let packet = |call, level| CallPacket {
        call,
        media: CallMedia::Picture(picture(level)),
    };
    // A picture of an old call does not go into this one.
    bus.to_service.push(packet(6, 1));
    tokio::time::sleep(Duration::from_millis(20)).await;
    bus.to_service.push(packet(7, 2));
    let CallOrder::Picture(number) = helper.next().await else {
        panic!("no picture");
    };
    assert_eq!(link.read(number), Some(picture(2)));

    let number = link.write(4, 2, 1, &[3; 12]).expect("write");
    helper.report(CallReport::Picture(number)).await;
    assert_eq!(soon(bus.from_service.next()).await, packet(7, 3));

    lab.act(CallAction::Camera { call: 7, on: false });
    assert!(!lab.call().await.camera);
    assert_eq!(helper.next().await, CallOrder::Camera(false));

    // The end of the call ends the helper, also with the camera task there.
    lab.act(CallAction::End { call: 7 });
    assert_eq!(helper.next().await, CallOrder::Stop);
}
