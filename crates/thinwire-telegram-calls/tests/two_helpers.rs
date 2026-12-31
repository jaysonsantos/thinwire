//! Two real helper processes call each other on this computer, with a key
//! that the test makes, a tone, and no Telegram account and no device.
#![cfg(feature = "telegram-calls")]

use std::process::Stdio;
use std::time::Duration;

use thinwire_ipc::{
    CALL_PIPE_VERSION, CallBytes, CallOrder, CallProtocol, CallReport, CallSound, CallStart,
    FrameReader, PictureLink, write_line,
};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

const LIMIT: Duration = Duration::from_secs(10);

struct Helper {
    child: Child,
    stdin: ChildStdin,
    reports: UnboundedReceiver<CallReport>,
    log: UnboundedReceiver<String>,
    protocol: CallProtocol,
    connected: bool,
    heard: bool,
    muted: Option<bool>,
    /// The end of the app, for the pictures.
    link: Option<PictureLink>,
    camera: Option<bool>,
    /// Size, turns, and the first byte of the newest picture.
    seen: Option<(u32, u32, u8, u8)>,
}

impl Helper {
    async fn start() -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_thinwire-telegram-calls-helper"))
            .arg("--test-tone")
            .env("RUST_LOG", "info")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .expect("helper");
        let stdin = child.stdin.take().expect("stdin");
        let mut lines = FrameReader::new(BufReader::new(child.stdout.take().expect("stdout")));
        let mut stderr = BufReader::new(child.stderr.take().expect("stderr")).lines();
        let (send, mut reports) = unbounded_channel();
        tokio::spawn(async move {
            while let Ok(Some(report)) = lines.next().await {
                let _ = send.send(report);
            }
        });
        let (send, log) = unbounded_channel();
        tokio::spawn(async move {
            while let Ok(Some(line)) = stderr.next_line().await {
                let _ = send.send(line);
            }
        });
        let first = tokio::time::timeout(LIMIT, reports.recv()).await;
        let Some(CallReport::Hello { version, protocol }) = first.expect("in time") else {
            panic!("no hello");
        };
        assert_eq!(version, CALL_PIPE_VERSION);
        assert!(!protocol.library_versions.is_empty());
        Self {
            child,
            stdin,
            reports,
            log,
            protocol,
            connected: false,
            heard: false,
            muted: None,
            link: None,
            camera: None,
            seen: None,
        }
    }

    async fn order(&mut self, order: CallOrder) {
        write_line(&mut self.stdin, &order).await.expect("order");
    }

    /// Send a gray picture, as the camera of the app does.
    async fn show(&mut self, level: u8) {
        let link = self.link.as_ref().expect("link");
        let bytes = thinwire_ipc::picture_bytes(640, 480).expect("size");
        let mut data = vec![128; bytes];
        data[..640 * 480].fill(level);
        let number = link.write(640, 480, 0, &data).expect("write");
        self.order(CallOrder::Picture(number)).await;
    }

    /// Take what waits. The signals are for the other side.
    fn take(&mut self) -> Vec<CallBytes> {
        let mut signals = Vec::new();
        while let Ok(report) = self.reports.try_recv() {
            match report {
                CallReport::Signal(data) => signals.push(data),
                CallReport::Connected => self.connected = true,
                CallReport::PeerMuted(muted) => self.muted = Some(muted),
                CallReport::Failed | CallReport::NoSound => panic!("{report:?}"),
                CallReport::PeerCamera(on) => self.camera = Some(on),
                CallReport::Picture(number) => {
                    let picture = self.link.as_ref().and_then(|link| link.read(number));
                    if let Some(picture) = picture {
                        let size = (picture.width, picture.height);
                        self.seen = Some((size.0, size.1, picture.turns, picture.data[0]));
                    }
                }
                CallReport::Hello { .. } => {}
            }
        }
        while let Ok(line) = self.log.try_recv() {
            self.heard |= line.contains("the test tone came back");
        }
        signals
    }
}

/// Carry the signals both ways until `done`, or fail at the limit.
async fn talk(one: &mut Helper, two: &mut Helper, what: &str, done: fn(&Helper, &Helper) -> bool) {
    exchange(one, two, what, &[], done).await;
}

/// The same, while the helpers in `cameras` (by number) send pictures.
async fn exchange(
    one: &mut Helper,
    two: &mut Helper,
    what: &str,
    cameras: &[u8],
    done: fn(&Helper, &Helper) -> bool,
) {
    let mut tick = tokio::time::interval(Duration::from_millis(20));
    let started = std::time::Instant::now();
    loop {
        assert!(started.elapsed() < LIMIT, "not in time: {what}");
        tick.tick().await;
        if cameras.contains(&1) {
            one.show(60).await;
        }
        if cameras.contains(&2) {
            two.show(200).await;
        }
        for signal in one.take() {
            two.order(CallOrder::Signal(signal)).await;
        }
        for signal in two.take() {
            one.order(CallOrder::Signal(signal)).await;
        }
        if done(one, two) {
            return;
        }
    }
}

#[tokio::test]
async fn two_helpers_hear_each_other_and_stop() {
    let (mut one, mut two) = tokio::join!(Helper::start(), Helper::start());
    for (helper, outbound) in [(&mut one, true), (&mut two, false)] {
        let (link, path) = PictureLink::create().expect("pictures");
        helper.link = Some(link);
        let versions = helper.protocol.library_versions.clone();
        helper
            .order(CallOrder::Start(CallStart {
                outbound,
                key: CallBytes((0..=255).collect()),
                servers: Vec::new(),
                versions,
                p2p: true,
                custom_parameters: String::new(),
                sound: CallSound::default(),
                pictures: Some(path),
            }))
            .await;
    }
    talk(&mut one, &mut two, "sound both ways", |one, two| {
        one.connected && two.connected && one.heard && two.heard
    })
    .await;
    one.order(CallOrder::Muted(true)).await;
    talk(&mut one, &mut two, "mute", |_, two| two.muted == Some(true)).await;
    one.order(CallOrder::Muted(false)).await;
    talk(&mut one, &mut two, "unmute", |_, two| {
        two.muted == Some(false)
    })
    .await;

    // The first camera starts in a voice call, then the other one too.
    one.order(CallOrder::Camera(true)).await;
    exchange(&mut one, &mut two, "a camera", &[1], |_, two| {
        two.camera == Some(true) && two.seen.is_some()
    })
    .await;
    let (width, height, turns, level) = two.seen.expect("picture");
    // The library can make the first pictures smaller, with the same shape.
    assert_eq!((width * 3, turns), (height * 4, 0));
    assert!(level.abs_diff(60) < 12, "{level}");
    two.order(CallOrder::Camera(true)).await;
    exchange(&mut one, &mut two, "both cameras", &[1, 2], |one, _| {
        one.camera == Some(true) && one.seen.is_some_and(|seen| seen.3.abs_diff(200) < 12)
    })
    .await;
    one.order(CallOrder::Camera(false)).await;
    talk(&mut one, &mut two, "camera off", |_, two| {
        two.camera == Some(false)
    })
    .await;
    // The sound did not stop for that.
    assert_eq!(two.muted, Some(false));

    // One ends by the order, with its pipe open, and one by a closed pipe.
    one.order(CallOrder::Stop).await;
    drop(two.stdin);
    let first = tokio::time::timeout(LIMIT, one.child.try_wait_until()).await;
    assert!(first.expect("one ends"));
    let second = tokio::time::timeout(LIMIT, two.child.wait()).await;
    assert!(second.expect("two ends").expect("status").success());
}

trait WaitWithPipe {
    async fn try_wait_until(&mut self) -> bool;
}

impl WaitWithPipe for Child {
    /// `Child::wait` closes stdin. This wait keeps it open.
    async fn try_wait_until(&mut self) -> bool {
        loop {
            if let Some(status) = self.try_wait().expect("status") {
                return status.success();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}
