//! The devices of a call, with GStreamer (ADR 0019).
//!
//! One thread owns every pipeline, so the UI thread never waits on a
//! device. The UI says what it wants ([`Want`]), and the thread opens and
//! closes the microphone, the speaker, and the camera to match. The sound
//! and the pictures go through the [`CallBus`] of the account.
//!
//! - Microphone: the echo of the speaker is removed with `webrtcdsp`, when
//!   the system has it. The bus gets frames of 60 ms.
//! - Camera: 640x480 at 20 pictures each second, H.264 constrained
//!   baseline. The window gets the same pictures with no encoder between.
//! - Pictures of the other side: decoded to RGBA.
//!
//! A Telegram call has its sound and its codec in the helper (ADR 0020):
//! then no sound device opens for the call, and the pictures of the bus are
//! I420.
//!
//! A part that does not open does not end the call: [`Problem`] says which
//! one it is. No log line has a device name or a text of GStreamer.

use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;
use gstreamer_video::prelude::*;
use thinwire_core::{CallDeviceKind, CallDevices};
use thinwire_protocol::call::{CALL_AUDIO_FRAME, CALL_AUDIO_RATE, CALL_VIDEO_CLOCK};
use thinwire_protocol::{CallBus, CallMedia, CallPacket, Picture, picture_bytes};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use super::{DeviceNames, Problem};
use crate::app::video::player::{Frame, frame_of, init};

/// How often the thread reads the errors of its pipelines.
const TICK: Duration = Duration::from_millis(100);
/// Sound that waits before the speaker plays it. It hides the jitter of
/// the network.
const PLAY_AHEAD: Duration = Duration::from_millis(80);
/// More sound than this waits: the new frame is dropped, so the delay does
/// not grow.
const PLAY_MAX: Duration = Duration::from_millis(400);
/// The least time between two requests for a keyframe.
const KEYFRAME_WAIT: Duration = Duration::from_millis(500);

/// H.264 encoders, the best first. Each one makes a low delay stream with
/// no B frames. An encoder that is not there, or that does not take a
/// property, gives the place to the next one. The Media Foundation encoder of
/// Windows has only the properties that the driver knows, so its second line
/// has the one that is always there. It makes B frames only when asked.
const ENCODERS: &[&str] = &[
    "openh264enc bitrate=700000 rate-control=bitrate complexity=low gop-size=60",
    "x264enc tune=zerolatency speed-preset=veryfast bitrate=700 key-int-max=60 bframes=0",
    "vtenc_h264 realtime=true allow-frame-reordering=false bitrate=700 max-keyframe-interval=60",
    "vah264enc bitrate=700 key-int-max=60 b-frames=0",
    "mfh264enc low-latency=true rc-mode=cbr bitrate=700 gop-size=60",
    "mfh264enc bitrate=700",
];

const DECODERS: &[&str] = &[
    "avdec_h264 max-threads=1",
    "openh264dec",
    "vtdec",
    "vah264dec",
    "d3d11h264dec",
];

/// What the camera gives. A camera can offer a large picture at 5 pictures
/// each second, so the first try asks for a normal one.
const CAMERA_CAPS: &[&str] = &[
    "video/x-raw,width=[320,1280],height=[240,960],framerate=[15/1,60/1];image/jpeg,width=[320,1280],height=[240,960],framerate=[15/1,60/1]",
    "video/x-raw;image/jpeg",
];

// region: what the window reads

/// The call whose media the devices serve.
#[derive(Clone)]
pub(crate) struct CallTarget {
    pub call: u64,
    pub bus: Arc<CallBus>,
    /// The adapter has the sound and the video codec.
    pub raw: bool,
}

impl PartialEq for CallTarget {
    fn eq(&self, other: &Self) -> bool {
        self.call == other.call && Arc::ptr_eq(&self.bus, &other.bus)
    }
}

/// Which devices are open, and for what.
#[derive(Clone, Default, PartialEq)]
pub(crate) struct Want {
    pub target: Option<CallTarget>,
    pub camera: bool,
    pub microphone: bool,
    pub devices: CallDevices,
}

impl Want {
    /// The call whose sound the devices of this engine have.
    fn sound(&self) -> Option<&CallTarget> {
        self.target.as_ref().filter(|target| !target.raw)
    }
}

enum Order {
    Want(Want),
    ListDevices,
    TestSound(Option<String>),
}

#[derive(Default)]
struct Shared {
    remote: Mutex<Option<Frame>>,
    preview: Mutex<Option<Frame>>,
    /// Quarter turns clockwise that make the remote picture upright.
    turns: AtomicU8,
    muted: AtomicBool,
    /// The level of the microphone, as the bits of an `f32` from 0 to 1.
    level: AtomicU32,
    names: Mutex<Option<DeviceNames>>,
    problems: Mutex<Vec<Problem>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Shared {
    fn problem(&self, problem: Problem, on: bool) {
        let mut problems = lock(&self.problems);
        problems.retain(|known| *known != problem);
        if on {
            problems.push(problem);
        }
    }
}

type Repaint = Arc<dyn Fn() + Send + Sync>;

/// The handle of the window. The thread ends when it is dropped.
pub(crate) struct CallEngine {
    orders: UnboundedSender<Order>,
    shared: Arc<Shared>,
    want: Want,
}

impl CallEngine {
    /// `repaint` runs on another thread after each new picture and level.
    pub(crate) fn new(repaint: impl Fn() + Send + Sync + 'static) -> Self {
        let (orders, inbox) = unbounded_channel();
        let shared = Arc::new(Shared::default());
        let worker = Worker {
            shared: Arc::clone(&shared),
            repaint: Arc::new(repaint),
            want: Want::default(),
            audio: None,
            camera: None,
            screen: None,
            plain: None,
            tone: None,
            epoch: Instant::now(),
            asked: None,
        };
        let started = std::thread::Builder::new()
            .name("thinwire-call".into())
            .spawn(move || run(worker, inbox));
        if started.is_err() {
            shared.problem(Problem::Unavailable, true);
        }
        Self {
            orders,
            shared,
            want: Want::default(),
        }
    }

    /// Open and close the devices to match `want`. Cheap when nothing
    /// changed: the window calls it for each frame.
    pub(crate) fn set(&mut self, want: Want) {
        if self.want != want {
            if self.want.target != want.target {
                *lock(&self.shared.remote) = None;
                self.shared.turns.store(0, Ordering::Relaxed);
            }
            if !want.camera {
                *lock(&self.shared.preview) = None;
            }
            self.want = want.clone();
            let _ = self.orders.send(Order::Want(want));
        }
    }

    /// The microphone sends silence at once.
    pub(crate) fn set_muted(&self, muted: bool) {
        self.shared.muted.store(muted, Ordering::Release);
    }

    pub(crate) fn list_devices(&self) {
        let _ = self.orders.send(Order::ListDevices);
    }

    /// Play a short tone on the speaker `device`.
    pub(crate) fn test_sound(&self, device: Option<String>) {
        let _ = self.orders.send(Order::TestSound(device));
    }

    pub(crate) fn take_remote(&self) -> Option<Frame> {
        lock(&self.shared.remote).take()
    }

    pub(crate) fn take_preview(&self) -> Option<Frame> {
        lock(&self.shared.preview).take()
    }

    pub(crate) fn turns(&self) -> u8 {
        self.shared.turns.load(Ordering::Relaxed) % 4
    }

    pub(crate) fn level(&self) -> f32 {
        f32::from_bits(self.shared.level.load(Ordering::Relaxed)).clamp(0.0, 1.0)
    }

    /// `None` until the thread answered [`Self::list_devices`].
    pub(crate) fn devices(&self) -> Option<DeviceNames> {
        lock(&self.shared.names).clone()
    }

    pub(crate) fn problems(&self) -> Vec<Problem> {
        lock(&self.shared.problems).clone()
    }
}

// endregion: what the window reads

// region: thread

struct Worker {
    shared: Arc<Shared>,
    repaint: Repaint,
    want: Want,
    audio: Option<Audio>,
    camera: Option<Camera>,
    screen: Option<Screen>,
    /// The pictures with no codec.
    plain: Option<PlainScreen>,
    tone: Option<Line>,
    /// The camera time counts from here, so it goes on when the camera
    /// starts again.
    epoch: Instant,
    asked: Option<Instant>,
}

fn run(mut worker: Worker, mut inbox: UnboundedReceiver<Order>) {
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
    else {
        worker.shared.problem(Problem::Unavailable, true);
        return;
    };
    if init().is_err() {
        worker.shared.problem(Problem::Unavailable, true);
        return;
    }
    runtime.block_on(async move {
        let mut tick = tokio::time::interval(TICK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            let bus = worker
                .want
                .target
                .as_ref()
                .map(|target| Arc::clone(&target.bus));
            let packet = async {
                match &bus {
                    Some(bus) => bus.from_service.next().await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                order = inbox.recv() => match order {
                    Some(order) => worker.order(order),
                    // The window is gone.
                    None => return,
                },
                packet = packet => worker.packet(packet),
                _ = tick.tick() => worker.check(),
            }
        }
    });
}

impl Worker {
    fn order(&mut self, order: Order) {
        match order {
            Order::Want(want) => self.want(want),
            Order::ListDevices => {
                *lock(&self.shared.names) = Some(device_names());
                (self.repaint)();
            }
            Order::TestSound(device) => {
                self.tone = Line::launch(
                    "audiotestsrc num-buffers=45 freq=660 volume=0.25 ! audioconvert ! audioresample ! identity name=out",
                )
                .and_then(|line| {
                    line.end_at("out", CallDeviceKind::Speaker, device.as_deref())?;
                    line.play()
                });
                self.shared.problem(Problem::Speaker, self.tone.is_none());
            }
        }
    }

    fn want(&mut self, want: Want) {
        let before = std::mem::replace(&mut self.want, want);
        let want = &self.want;
        let other_call = before.target != want.target;
        if other_call {
            self.screen = None;
            self.plain = None;
            self.asked = None;
        }
        let sound = want.sound().is_some() || want.microphone;
        if !sound {
            self.audio = None;
            self.shared.level.store(0, Ordering::Relaxed);
            self.shared.problem(Problem::Microphone, false);
            self.shared.problem(Problem::Speaker, false);
        } else if self.audio.is_none()
            || other_call
            || before.devices.microphone != want.devices.microphone
            || before.devices.speaker != want.devices.speaker
        {
            // The old one first: a device can take only one reader.
            self.audio = None;
            self.audio = self.open_audio(AudioMode::Clean);
        }
        if !want.camera {
            self.camera = None;
            self.shared.problem(Problem::Camera, false);
        } else if self.camera.is_none()
            || other_call
            || before.devices.camera != want.devices.camera
        {
            self.camera = None;
            self.camera = self.open_camera(0);
        }
    }

    fn open_audio(&self, first: AudioMode) -> Option<Audio> {
        let mut mode = Some(first);
        while let Some(now) = mode {
            if let Some(audio) = Audio::open(now, &self.want, &self.shared, &self.repaint) {
                self.shared
                    .problem(Problem::Microphone, now == AudioMode::NoMicrophone);
                self.shared.problem(Problem::Speaker, false);
                return Some(audio);
            }
            mode = now.next();
        }
        self.shared.problem(Problem::Microphone, true);
        self.shared.problem(Problem::Speaker, true);
        None
    }

    fn open_camera(&self, first: usize) -> Option<Camera> {
        let ways = CAMERA_CAPS.len() * ENCODERS.len();
        for way in first..ways {
            if let Some(camera) =
                Camera::open(way, &self.want, &self.shared, &self.repaint, self.epoch)
            {
                self.shared.problem(Problem::Camera, false);
                return Some(camera);
            }
        }
        self.shared.problem(Problem::Camera, true);
        *lock(&self.shared.preview) = None;
        (self.repaint)();
        None
    }

    /// Media of the service.
    fn packet(&mut self, packet: CallPacket) {
        let Some(target) = &self.want.target else {
            return;
        };
        if packet.call != target.call {
            return;
        }
        match packet.media {
            CallMedia::Audio(samples) => {
                if let Some(audio) = &mut self.audio {
                    audio.play(&samples);
                }
            }
            CallMedia::Video {
                data,
                keyframe,
                orientation,
                ..
            } => {
                self.shared.turns.store(orientation, Ordering::Relaxed);
                if self.screen.is_none() {
                    // A decoder starts at a keyframe only.
                    if !keyframe {
                        self.ask_keyframe();
                        return;
                    }
                    self.screen = Screen::open(0, &self.shared, &self.repaint);
                    if self.screen.is_none() {
                        self.shared.problem(Problem::Unavailable, true);
                    }
                }
                if let Some(screen) = &self.screen {
                    screen.show(data);
                }
            }
            CallMedia::Picture(picture) => {
                self.shared.turns.store(picture.turns, Ordering::Relaxed);
                let size = (picture.width, picture.height);
                if self.plain.as_ref().is_none_or(|plain| plain.size != size) {
                    self.plain = PlainScreen::open(size, &self.shared, &self.repaint);
                    let failed = self.plain.is_none();
                    self.shared.problem(Problem::Unavailable, failed);
                }
                if let Some(plain) = &self.plain {
                    plain.show(picture.data);
                }
            }
            CallMedia::KeyframeNeeded => {
                if let Some(camera) = &self.camera {
                    camera.keyframe();
                }
            }
        }
    }

    fn ask_keyframe(&mut self) {
        if self.asked.is_some_and(|at| at.elapsed() < KEYFRAME_WAIT) {
            return;
        }
        self.asked = Some(Instant::now());
        if let Some(target) = &self.want.target {
            target.bus.to_service.push(CallPacket {
                call: target.call,
                media: CallMedia::KeyframeNeeded,
            });
        }
    }

    /// Read the errors. A part that broke opens again in its next way.
    fn check(&mut self) {
        if let Some(mode) = self
            .audio
            .as_ref()
            .filter(|audio| audio.line.broken())
            .map(|audio| audio.mode)
        {
            tracing::warn!(?mode, "the sound devices of a call failed");
            self.audio = None;
            self.audio = match mode.next() {
                Some(next) => self.open_audio(next),
                None => {
                    self.shared.problem(Problem::Speaker, true);
                    None
                }
            };
            (self.repaint)();
        }
        if let Some(way) = self
            .camera
            .as_ref()
            .filter(|camera| camera.line.broken())
            .map(|camera| camera.way)
        {
            tracing::warn!(way, "the camera of a call failed");
            self.camera = None;
            self.camera = self.open_camera(way + 1);
        }
        if let Some(way) = self
            .screen
            .as_ref()
            .filter(|screen| screen.line.broken())
            .map(|screen| screen.way)
        {
            tracing::warn!(way, "the pictures of a call did not decode");
            // The same decoder can take the next keyframe: a broken stream
            // is no reason to leave it. The first picture decides.
            let next = if lock(&self.shared.remote).is_some() || way + 1 >= DECODERS.len() {
                way
            } else {
                way + 1
            };
            self.screen = Screen::open(next, &self.shared, &self.repaint);
            self.asked = None;
            self.ask_keyframe();
        }
        // The next picture opens it again.
        self.plain.take_if(|plain| plain.line.broken());
        if self.tone.as_ref().is_some_and(Line::over) {
            self.tone = None;
        }
    }
}

// endregion: thread

// region: pipelines

/// One running pipeline. It stops when it is dropped.
struct Line(gst::Pipeline);

impl Drop for Line {
    fn drop(&mut self) {
        let _ = self.0.set_state(gst::State::Null);
    }
}

impl Line {
    /// The description comes from this file only, never from a device.
    fn launch(description: &str) -> Option<Self> {
        gst::parse::launch(description)
            .ok()?
            .downcast::<gst::Pipeline>()
            .ok()
            .map(Self)
    }

    fn element(&self, name: &str) -> Option<gst::Element> {
        self.0.by_name(name)
    }

    /// Put the device in front of the element `name`.
    fn start_at(&self, name: &str, kind: CallDeviceKind, device: Option<&str>) -> Option<()> {
        let source = device_element(kind, device)?;
        self.0.add(&source).ok()?;
        source.link(&self.element(name)?).ok()
    }

    /// Put the device after the element `name`.
    fn end_at(&self, name: &str, kind: CallDeviceKind, device: Option<&str>) -> Option<()> {
        let sink = device_element(kind, device)?;
        self.0.add(&sink).ok()?;
        self.element(name)?.link(&sink).ok()
    }

    fn play(self) -> Option<Self> {
        self.0.set_state(gst::State::Playing).ok()?;
        Some(self)
    }

    fn has(&self, wanted: impl Fn(&gst::MessageView<'_>) -> bool) -> bool {
        let Some(bus) = self.0.bus() else {
            return true;
        };
        let mut seen = false;
        while let Some(message) = bus.pop() {
            seen |= wanted(&message.view());
        }
        seen
    }

    fn broken(&self) -> bool {
        self.has(|view| matches!(view, gst::MessageView::Error(_)))
    }

    fn over(&self) -> bool {
        self.has(|view| matches!(view, gst::MessageView::Error(_) | gst::MessageView::Eos(_)))
    }
}

fn app_sink(line: &Line, name: &str) -> Option<gst_app::AppSink> {
    line.element(name)?.downcast().ok()
}

fn app_src(line: &Line, name: &str) -> Option<gst_app::AppSrc> {
    line.element(name)?.downcast().ok()
}

/// How the microphone opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AudioMode {
    /// With no echo and less noise.
    Clean,
    Plain,
    /// The user hears the other side only.
    NoMicrophone,
}

impl AudioMode {
    const fn next(self) -> Option<Self> {
        match self {
            Self::Clean => Some(Self::Plain),
            Self::Plain => Some(Self::NoMicrophone),
            Self::NoMicrophone => None,
        }
    }
}

struct Audio {
    mode: AudioMode,
    line: Line,
    speaker: Option<gst_app::AppSrc>,
    /// The running time of the end of the sound that waits.
    until: gst::ClockTime,
}

impl Audio {
    fn open(mode: AudioMode, want: &Want, shared: &Arc<Shared>, repaint: &Repaint) -> Option<Self> {
        let raw = format!(
            "audio/x-raw,format=S16LE,layout=interleaved,channels=1,rate={CALL_AUDIO_RATE}"
        );
        // The echo canceller finds its probe by name, in the whole process.
        let (clean, probe) = match mode {
            AudioMode::Clean if want.sound().is_some() => (
                "webrtcdsp probe=thinwire-echo ! ",
                "webrtcechoprobe name=thinwire-echo ! ",
            ),
            _ => ("", ""),
        };
        let mut description = String::new();
        if mode != AudioMode::NoMicrophone {
            description.push_str(&format!(
                "queue name=in max-size-time=200000000 leaky=downstream ! audioconvert ! audioresample ! {raw} ! {clean}appsink name=mic sync=false max-buffers=20 drop=true "
            ));
        }
        if want.sound().is_some() {
            description.push_str(&format!(
                "appsrc name=play format=time caps=\"{raw}\" ! {probe}audioconvert ! audioresample ! identity name=out"
            ));
        }
        if description.is_empty() {
            return None;
        }
        let line = Line::launch(&description)?;
        if mode != AudioMode::NoMicrophone {
            line.start_at(
                "in",
                CallDeviceKind::Microphone,
                want.devices.microphone.as_deref(),
            )?;
            let sink = app_sink(&line, "mic")?;
            let mut microphone = Microphone {
                target: want.sound().cloned(),
                shared: Arc::clone(shared),
                repaint: Arc::clone(repaint),
                waiting: Vec::with_capacity(CALL_AUDIO_FRAME * 2),
            };
            sink.set_callbacks(
                gst_app::AppSinkCallbacks::builder()
                    .new_sample(move |sink| {
                        let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                        if let Some(map) = sample
                            .buffer()
                            .and_then(|buffer| buffer.map_readable().ok())
                        {
                            microphone.take(&map);
                        }
                        Ok(gst::FlowSuccess::Ok)
                    })
                    .build(),
            );
        }
        let speaker = if want.sound().is_some() {
            line.end_at(
                "out",
                CallDeviceKind::Speaker,
                want.devices.speaker.as_deref(),
            )?;
            let speaker = app_src(&line, "play")?;
            // A speaker with no data holds the whole pipeline: without this
            // silence, the microphone sends nothing until the other side
            // makes a sound.
            let _ = speaker.push_buffer(sound_buffer(&[0; CALL_AUDIO_FRAME], gst::ClockTime::ZERO));
            Some(speaker)
        } else {
            None
        };
        Some(Self {
            mode,
            line: line.play()?,
            speaker,
            until: gst::ClockTime::ZERO,
        })
    }

    /// Play sound of the other side after the sound that waits.
    fn play(&mut self, samples: &[i16]) {
        let Some(speaker) = &self.speaker else {
            return;
        };
        let Some(now) = speaker.current_running_time() else {
            return;
        };
        let length = sound_length(samples.len());
        let ahead = |wait: Duration| {
            now + gst::ClockTime::from_nseconds(u64::try_from(wait.as_nanos()).unwrap_or(0))
        };
        if self.until < now {
            // A gap, or the first frame.
            self.until = ahead(PLAY_AHEAD);
        } else if self.until > ahead(PLAY_MAX) {
            return;
        }
        let buffer = sound_buffer(samples, self.until);
        self.until += length;
        let _ = speaker.push_buffer(buffer);
    }
}

fn sound_length(samples: usize) -> gst::ClockTime {
    gst::ClockTime::from_nseconds(samples as u64 * 1_000_000_000 / u64::from(CALL_AUDIO_RATE))
}

/// `samples` for the speaker, to play at the running time `at`.
fn sound_buffer(samples: &[i16], at: gst::ClockTime) -> gst::Buffer {
    let bytes: Vec<u8> = samples
        .iter()
        .flat_map(|sample| sample.to_le_bytes())
        .collect();
    let mut buffer = gst::Buffer::from_slice(bytes);
    if let Some(buffer) = buffer.get_mut() {
        buffer.set_pts(at);
        buffer.set_duration(sound_length(samples.len()));
    }
    buffer
}

/// The samples of the microphone, in frames of a call.
struct Microphone {
    target: Option<CallTarget>,
    shared: Arc<Shared>,
    repaint: Repaint,
    waiting: Vec<i16>,
}

impl Microphone {
    fn take(&mut self, bytes: &[u8]) {
        self.waiting.extend(
            bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| i16::from_le_bytes(*pair)),
        );
        while self.waiting.len() >= CALL_AUDIO_FRAME {
            let mut frame: Vec<i16> = self.waiting.drain(..CALL_AUDIO_FRAME).collect();
            if self.shared.muted.load(Ordering::Acquire) {
                frame.fill(0);
            }
            self.shared
                .level
                .store(loudness(&frame).to_bits(), Ordering::Relaxed);
            match &self.target {
                Some(target) => {
                    target.bus.to_service.push(CallPacket {
                        call: target.call,
                        media: CallMedia::Audio(frame),
                    });
                }
                // The meter of the settings.
                None => (self.repaint)(),
            }
        }
    }
}

/// The loudness of a frame for a meter: -60 dB is 0, and full is 1.
fn loudness(frame: &[i16]) -> f32 {
    if frame.is_empty() {
        return 0.0;
    }
    let sum: f64 = frame.iter().map(|s| f64::from(*s) * f64::from(*s)).sum();
    #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
    let rms = ((sum / frame.len() as f64).sqrt() / 32768.0) as f32;
    if rms <= 0.001 {
        0.0
    } else {
        (1.0 + rms.log10() / 3.0).clamp(0.0, 1.0)
    }
}

struct Camera {
    line: Line,
    /// Which camera caps and which encoder.
    way: usize,
    encoded: Option<gst_app::AppSink>,
}

impl Camera {
    fn open(
        way: usize,
        want: &Want,
        shared: &Arc<Shared>,
        repaint: &Repaint,
        epoch: Instant,
    ) -> Option<Self> {
        let caps = CAMERA_CAPS.get(way / ENCODERS.len())?;
        let encoder = ENCODERS.get(way % ENCODERS.len())?;
        let raw = want.target.as_ref().is_some_and(|target| target.raw);
        if raw && !way.is_multiple_of(ENCODERS.len()) {
            // There is no encoder to try.
            return None;
        }
        let mut description = format!(
            "capsfilter name=in caps=\"{caps}\" ! decodebin ! queue max-size-buffers=2 leaky=downstream ! videoconvertscale add-borders=true ! videorate drop-only=false ! video/x-raw,width=640,height=480,pixel-aspect-ratio=1/1,framerate=20/1 ! tee name=split \
            split. ! queue max-size-buffers=1 leaky=downstream ! videoconvert ! video/x-raw,format=RGBA ! appsink name=preview sync=false max-buffers=1 drop=true "
        );
        if raw {
            description.push_str("split. ! queue max-size-buffers=1 leaky=downstream ! videoconvert ! video/x-raw,format=I420 ! appsink name=plain sync=false max-buffers=1 drop=true");
        } else if want.target.is_some() {
            description.push_str(&format!(
                "split. ! queue max-size-buffers=2 leaky=downstream ! videoconvert ! video/x-raw,format=(string){{ I420, NV12 }} ! {encoder} ! video/x-h264,profile=(string){{ constrained-baseline, baseline }} ! h264parse config-interval=-1 ! video/x-h264,stream-format=byte-stream,alignment=au ! appsink name=encoded sync=false max-buffers=10 drop=false"
            ));
        }
        let line = Line::launch(&description)?;
        line.start_at("in", CallDeviceKind::Camera, want.devices.camera.as_deref())?;
        show_frames(&app_sink(&line, "preview")?, shared, repaint, |shared| {
            &shared.preview
        });
        let encoded = match &want.target {
            Some(target) if raw => {
                send_plain(&app_sink(&line, "plain")?, target.clone());
                None
            }
            Some(target) => {
                let sink = app_sink(&line, "encoded")?;
                send_pictures(&sink, target.clone(), epoch);
                Some(sink)
            }
            None => None,
        };
        Some(Self {
            line: line.play()?,
            way,
            encoded,
        })
    }

    /// The other side lost a picture: the next one is whole.
    fn keyframe(&self) {
        if let Some(sink) = &self.encoded {
            let event = gst_video::UpstreamForceKeyUnitEvent::builder()
                .all_headers(true)
                .build();
            let _ = sink.send_event(event);
        }
    }
}

/// Send each H.264 picture to the bus. `epoch` gives the time of a
/// picture: the time of the pipeline starts at 0 for each camera start.
fn send_pictures(sink: &gst_app::AppSink, target: CallTarget, epoch: Instant) {
    let weak = sink.downgrade();
    sink.set_callbacks(
        gst_app::AppSinkCallbacks::builder()
            .new_sample(move |sink| {
                let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                let Some(buffer) = sample.buffer() else {
                    return Ok(gst::FlowSuccess::Ok);
                };
                let Ok(map) = buffer.map_readable() else {
                    return Ok(gst::FlowSuccess::Ok);
                };
                let whole = target.bus.to_service.push(CallPacket {
                    call: target.call,
                    media: CallMedia::Video {
                        data: map.to_vec(),
                        timestamp: ticks(epoch.elapsed()),
                        keyframe: !buffer.flags().contains(gst::BufferFlags::DELTA_UNIT),
                        orientation: 0,
                    },
                });
                if !whole && let Some(sink) = weak.upgrade() {
                    let event = gst_video::UpstreamForceKeyUnitEvent::builder()
                        .all_headers(true)
                        .build();
                    let _ = sink.send_event(event);
                }
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );
}

/// Send each picture as it is.
fn send_plain(sink: &gst_app::AppSink, target: CallTarget) {
    sink.set_callbacks(
        gst_app::AppSinkCallbacks::builder()
            .new_sample(move |sink| {
                let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                if let Some(picture) = plain_picture(&sample) {
                    target.bus.to_service.push(CallPacket {
                        call: target.call,
                        media: CallMedia::Picture(picture),
                    });
                }
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );
}

/// An I420 sample with no padding.
fn plain_picture(sample: &gst::Sample) -> Option<Picture> {
    let info = gst_video::VideoInfo::from_caps(sample.caps()?).ok()?;
    let frame = gst_video::VideoFrameRef::from_buffer_ref_readable(sample.buffer()?, &info).ok()?;
    let (width, height) = (frame.width(), frame.height());
    let mut data = Vec::with_capacity(picture_bytes(width, height)?);
    for (plane, width, height) in [
        (0, width, height),
        (1, width.div_ceil(2), height.div_ceil(2)),
        (2, width.div_ceil(2), height.div_ceil(2)),
    ] {
        let stride = usize::try_from(*frame.plane_stride().get(plane as usize)?).ok()?;
        let rows = frame.plane_data(plane).ok()?.chunks(stride);
        for row in rows.take(height as usize) {
            data.extend_from_slice(row.get(..width as usize)?);
        }
    }
    Some(Picture {
        width,
        height,
        turns: 0,
        data,
    })
}

/// The time in ticks of the video clock. It wraps, as the wire says.
fn ticks(time: Duration) -> u32 {
    let ticks = time.as_micros() * u128::from(CALL_VIDEO_CLOCK) / 1_000_000;
    #[allow(clippy::cast_possible_truncation)]
    let wrapped = (ticks & u128::from(u32::MAX)) as u32;
    wrapped
}

fn show_frames(
    sink: &gst_app::AppSink,
    shared: &Arc<Shared>,
    repaint: &Repaint,
    slot: fn(&Shared) -> &Mutex<Option<Frame>>,
) {
    let shared = Arc::clone(shared);
    let repaint = Arc::clone(repaint);
    sink.set_callbacks(
        gst_app::AppSinkCallbacks::builder()
            .new_sample(move |sink| {
                let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                if let Some(frame) = frame_of(&sample) {
                    *lock(slot(&shared)) = Some(frame);
                    repaint();
                }
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );
}

struct Screen {
    line: Line,
    way: usize,
    source: gst_app::AppSrc,
}

impl Screen {
    fn open(first: usize, shared: &Arc<Shared>, repaint: &Repaint) -> Option<Self> {
        (first..DECODERS.len()).find_map(|way| {
            let decoder = DECODERS.get(way)?;
            let line = Line::launch(&format!(
                "appsrc name=pictures is-live=true format=time do-timestamp=true caps=\"video/x-h264,stream-format=byte-stream,alignment=au\" ! h264parse ! {decoder} ! videoconvert ! video/x-raw,format=RGBA ! appsink name=screen sync=false max-buffers=1 drop=true"
            ))?;
            show_frames(&app_sink(&line, "screen")?, shared, repaint, |shared| {
                &shared.remote
            });
            let source = app_src(&line, "pictures")?;
            Some(Self {
                line: line.play()?,
                way,
                source,
            })
        })
    }

    fn show(&self, data: Vec<u8>) {
        let _ = self.source.push_buffer(gst::Buffer::from_slice(data));
    }
}

/// Pictures of one size with no codec: only the color changes.
struct PlainScreen {
    line: Line,
    size: (u32, u32),
    source: gst_app::AppSrc,
}

impl PlainScreen {
    fn open(size: (u32, u32), shared: &Arc<Shared>, repaint: &Repaint) -> Option<Self> {
        let (width, height) = size;
        let line = Line::launch(&format!(
            "appsrc name=pictures is-live=true format=time do-timestamp=true caps=\"video/x-raw,format=I420,width={width},height={height},framerate=0/1\" ! queue max-size-buffers=2 leaky=downstream ! videoconvert ! video/x-raw,format=RGBA ! appsink name=screen sync=false max-buffers=1 drop=true"
        ))?;
        show_frames(&app_sink(&line, "screen")?, shared, repaint, |shared| {
            &shared.remote
        });
        let source = app_src(&line, "pictures")?;
        Some(Self {
            line: line.play()?,
            size,
            source,
        })
    }

    fn show(&self, data: Vec<u8>) {
        let (width, height) = self.size;
        let (half, rows) = (width.div_ceil(2) as usize, height.div_ceil(2) as usize);
        let luma = width as usize * height as usize;
        let mut buffer = gst::Buffer::from_slice(data);
        // GStreamer expects padding at the end of a row, and there is none.
        let described = buffer.get_mut().is_some_and(|buffer| {
            gst_video::VideoMeta::add_full(
                buffer,
                gst_video::VideoFrameFlags::empty(),
                gst_video::VideoFormat::I420,
                width,
                height,
                &[0, luma, luma + half * rows],
                &[width.cast_signed(), half as i32, half as i32],
            )
            .is_ok()
        });
        if described {
            let _ = self.source.push_buffer(buffer);
        }
    }
}

// endregion: pipelines

// region: devices

const fn device_class(kind: CallDeviceKind) -> &'static str {
    match kind {
        CallDeviceKind::Camera => "Video/Source",
        CallDeviceKind::Microphone => "Audio/Source",
        CallDeviceKind::Speaker => "Audio/Sink",
    }
}

/// The devices of one kind, with one entry for each name: the same device
/// can come from two providers.
fn devices_of(kind: CallDeviceKind) -> Vec<(String, gst::Device)> {
    let monitor = gst::DeviceMonitor::new();
    if monitor.add_filter(Some(device_class(kind)), None).is_none() || monitor.start().is_err() {
        return Vec::new();
    }
    let mut found: Vec<(String, gst::Device)> = Vec::new();
    for device in monitor.devices() {
        // "Monitor of ..." is the sound of a speaker, not a microphone.
        let is_monitor = device.properties().is_some_and(|properties| {
            properties
                .get::<String>("device.class")
                .is_ok_and(|class| class == "monitor")
        });
        let name = device.display_name().to_string();
        if !is_monitor && !name.is_empty() && !found.iter().any(|(known, _)| *known == name) {
            found.push((name, device));
        }
    }
    monitor.stop();
    found
}

fn device_names() -> DeviceNames {
    let names = |kind| {
        devices_of(kind)
            .into_iter()
            .map(|(name, _)| name)
            .collect::<Vec<_>>()
    };
    DeviceNames {
        cameras: names(CallDeviceKind::Camera),
        microphones: names(CallDeviceKind::Microphone),
        speakers: names(CallDeviceKind::Speaker),
    }
}

/// The element of a device. A device that is not there gives the default
/// one: a headset that is unplugged must not end the calls.
fn device_element(kind: CallDeviceKind, name: Option<&str>) -> Option<gst::Element> {
    #[cfg(test)]
    if let Some(element) = tests::fake_device(kind, name) {
        return Some(element);
    }
    if let Some(name) = name
        && let Some(element) = devices_of(kind)
            .into_iter()
            .find(|(known, _)| known == name)
            .and_then(|(_, device)| device.create_element(None).ok())
    {
        return Some(element);
    }
    // The automatic elements give an empty test source when there is no
    // device. The call must say that the device is missing.
    match kind {
        CallDeviceKind::Camera => {
            let (_, camera) = devices_of(kind).into_iter().next()?;
            camera.create_element(None).ok()
        }
        CallDeviceKind::Microphone if devices_of(kind).is_empty() => None,
        CallDeviceKind::Microphone => gst::ElementFactory::make("autoaudiosrc").build().ok(),
        CallDeviceKind::Speaker => gst::ElementFactory::make("autoaudiosink").build().ok(),
    }
}

// endregion: devices

#[cfg(test)]
mod tests {
    use super::*;

    /// The name that a test gives its devices: a test picture, a tone, and
    /// a speaker with no sound.
    const FAKE: &str = "test device";
    const BROKEN: &str = "broken device";

    /// A test never opens a device of the computer. So a fake device that
    /// GStreamer cannot make ends the test: `None` gives the real one.
    pub(super) fn fake_device(kind: CallDeviceKind, name: Option<&str>) -> Option<gst::Element> {
        let factory = match (name?, kind) {
            (FAKE, CallDeviceKind::Camera) => "videotestsrc",
            (FAKE, CallDeviceKind::Microphone) => "audiotestsrc",
            (FAKE, CallDeviceKind::Speaker) => "fakesink",
            (BROKEN, _) => {
                let element = gst::ElementFactory::make("filesrc")
                    .property("location", "/thinwire-no-such-device")
                    .build();
                return Some(element.expect("the broken test device"));
            }
            _ => return None,
        };
        let element = gst::ElementFactory::make(factory)
            .build()
            .expect("the plugin of the test device");
        if factory == "fakesink" {
            element.set_property("sync", true);
        } else {
            element.set_property("is-live", true);
        }
        Some(element)
    }

    fn devices(camera: &str, microphone: &str) -> CallDevices {
        CallDevices {
            camera: Some(camera.into()),
            microphone: Some(microphone.into()),
            speaker: Some(FAKE.into()),
        }
    }

    fn has(element: &str) -> bool {
        gst::ElementFactory::find(element).is_some()
    }

    /// This system has an element of the list. The first word is its name.
    fn any_of(list: &[&str]) -> bool {
        list.iter()
            .filter_map(|line| line.split_whitespace().next())
            .any(has)
    }

    fn wait<T>(what: &str, mut ready: impl FnMut() -> Option<T>) -> T {
        let end = Instant::now() + Duration::from_secs(15);
        while Instant::now() < end {
            if let Some(value) = ready() {
                return value;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("no {what} in time");
    }

    /// Two computers in one process: what one sends, the other one gets.
    /// The camera picture goes through the encoder, the bus, and the
    /// decoder, and the sound goes to the speaker.
    #[test]
    fn a_call_sends_its_camera_and_shows_the_other_one() {
        init().expect("gstreamer");
        if !any_of(ENCODERS) || !any_of(DECODERS) || !has("h264parse") {
            eprintln!("skipped: this system has no H.264 encoder and decoder");
            return;
        }
        let bus = Arc::new(CallBus::default());
        let mut engine = CallEngine::new(|| {});
        engine.set(Want {
            target: Some(CallTarget {
                call: 7,
                bus: Arc::clone(&bus),
                raw: false,
            }),
            camera: true,
            microphone: true,
            devices: devices(FAKE, FAKE),
        });
        let (mut sounds, mut pictures, mut last) = (0, 0, None);
        let remote = wait("picture of the other side", || {
            while let Some(packet) = bus.to_service.try_next() {
                assert_eq!(packet.call, 7);
                match &packet.media {
                    CallMedia::Audio(samples) => {
                        assert_eq!(samples.len(), CALL_AUDIO_FRAME);
                        assert!(samples.iter().any(|sample| *sample != 0), "a tone");
                        sounds += 1;
                    }
                    CallMedia::Video {
                        data,
                        timestamp,
                        keyframe,
                        ..
                    } => {
                        assert!(data.starts_with(&[0, 0, 0, 1]), "Annex B");
                        assert!(last.is_none_or(|last| *timestamp > last));
                        assert!(pictures > 0 || *keyframe, "a keyframe first");
                        last = Some(*timestamp);
                        pictures += 1;
                    }
                    CallMedia::Picture(_) => panic!("a picture with no codec"),
                    CallMedia::KeyframeNeeded => {}
                }
                bus.from_service.push(packet);
            }
            engine.take_remote().filter(|_| sounds > 3)
        });
        assert_eq!((remote.width, remote.height), (640, 480));
        // The echo canceller fades the microphone in at its start.
        wait("a level", || (engine.level() > 0.3).then_some(()));
        assert!(wait("own picture", || engine.take_preview()).width == 640);
        assert!(engine.problems().is_empty(), "{:?}", engine.problems());

        // The other side asks for a keyframe, and it gets one soon: the
        // next one by itself comes after 60 pictures (3 s).
        while bus.to_service.try_next().is_some() {}
        bus.from_service.push(CallPacket {
            call: 7,
            media: CallMedia::KeyframeNeeded,
        });
        let asked = Instant::now();
        wait("keyframe", || {
            std::iter::from_fn(|| bus.to_service.try_next())
                .any(|packet| matches!(packet.media, CallMedia::Video { keyframe: true, .. }))
                .then_some(())
        });
        assert!(asked.elapsed() < Duration::from_millis(1500));

        // Mute sends silence.
        engine.set_muted(true);
        std::thread::sleep(Duration::from_millis(200));
        while bus.to_service.try_next().is_some() {}
        let silent = wait("sound", || match bus.to_service.try_next()?.media {
            CallMedia::Audio(samples) => Some(samples),
            _ => None,
        });
        assert!(silent.iter().all(|sample| *sample == 0));

        // The end of the call closes the devices.
        engine.set(Want::default());
        std::thread::sleep(Duration::from_millis(500));
        while bus.to_service.try_next().is_some() {}
        std::thread::sleep(Duration::from_millis(300));
        assert!(bus.to_service.try_next().is_none());
    }

    /// The sending half needs no decoder. A Windows computer with no graphics
    /// card that decodes H.264 tests the encoder of the release with this.
    #[test]
    fn a_camera_sends_pictures_from_a_keyframe_on() {
        init().expect("gstreamer");
        if !cfg!(windows) && (!any_of(ENCODERS) || !has("h264parse")) {
            eprintln!("skipped: this system has no H.264 encoder");
            return;
        }
        let bus = Arc::new(CallBus::default());
        let mut engine = CallEngine::new(|| {});
        engine.set(Want {
            target: Some(CallTarget {
                call: 3,
                bus: Arc::clone(&bus),
                raw: false,
            }),
            camera: true,
            microphone: false,
            devices: devices(FAKE, FAKE),
        });
        let mut pictures = 0;
        wait("five pictures", || {
            while let Some(packet) = bus.to_service.try_next() {
                if let CallMedia::Video { data, keyframe, .. } = packet.media {
                    assert!(data.starts_with(&[0, 0, 0, 1]), "Annex B");
                    assert!(pictures > 0 || keyframe, "a keyframe first");
                    pictures += 1;
                }
            }
            (pictures >= 5).then_some(())
        });
        assert!(engine.problems().is_empty(), "{:?}", engine.problems());
    }

    /// The helper of a Telegram call has the sound and the codec: the
    /// camera gives whole pictures, and no sound device opens.
    #[test]
    fn a_call_with_no_codec_here_sends_and_shows_plain_pictures() {
        init().expect("gstreamer");
        let bus = Arc::new(CallBus::default());
        let mut engine = CallEngine::new(|| {});
        engine.set(Want {
            target: Some(CallTarget {
                call: 9,
                bus: Arc::clone(&bus),
                raw: true,
            }),
            camera: true,
            microphone: false,
            devices: devices(FAKE, BROKEN),
        });
        let sent = wait("own camera", || match bus.to_service.try_next()?.media {
            CallMedia::Picture(picture) => Some(picture),
            other => panic!("{other:?}"),
        });
        assert_eq!((sent.width, sent.height), (640, 480));
        assert_eq!(picture_bytes(640, 480), Some(sent.data.len()));

        // A size with odd halves has padding in GStreamer and none here.
        let (width, height) = (270, 482);
        let luma = 270 * 482;
        let mut data = vec![81; luma];
        data.extend(vec![90; luma / 4]);
        data.extend(vec![240; luma / 4]);
        assert_eq!(picture_bytes(width, height), Some(data.len()));
        let shown = wait("the other side", || {
            bus.from_service.push(CallPacket {
                call: 9,
                media: CallMedia::Picture(Picture {
                    width,
                    height,
                    turns: 1,
                    data: data.clone(),
                }),
            });
            engine.take_remote()
        });
        assert_eq!((shown.width, shown.height), (width, height));
        assert!(
            shown
                .rgba
                .as_chunks::<4>()
                .0
                .iter()
                .all(|[red, green, blue, _]| *red > 200 && *green < 60 && *blue < 60),
            "every pixel is red"
        );
        assert_eq!(engine.turns(), 1);
        assert!(engine.problems().is_empty(), "{:?}", engine.problems());
    }

    #[test]
    fn a_camera_and_a_microphone_that_fail_are_told() {
        init().expect("gstreamer");
        let mut engine = CallEngine::new(|| {});
        engine.set(Want {
            target: Some(CallTarget {
                call: 1,
                bus: Arc::default(),
                raw: false,
            }),
            camera: true,
            microphone: true,
            devices: devices(BROKEN, BROKEN),
        });
        wait("the problems", || {
            let problems = engine.problems();
            (problems.contains(&Problem::Camera) && problems.contains(&Problem::Microphone))
                .then_some(())
        });
        assert!(
            !engine.problems().contains(&Problem::Speaker),
            "the user still hears the other side"
        );
    }

    /// The microphone does not wait for the sound of the other side.
    #[test]
    fn the_microphone_sends_while_the_other_side_is_silent() {
        init().expect("gstreamer");
        let bus = Arc::new(CallBus::default());
        let mut engine = CallEngine::new(|| {});
        engine.set(Want {
            target: Some(CallTarget {
                call: 2,
                bus: Arc::clone(&bus),
                raw: false,
            }),
            camera: false,
            microphone: true,
            devices: devices(FAKE, FAKE),
        });
        wait("sound", || bus.to_service.try_next());
        assert!(engine.problems().is_empty(), "{:?}", engine.problems());
    }

    /// The settings show the camera and the meter with no call.
    #[test]
    fn the_device_test_needs_no_call() {
        init().expect("gstreamer");
        let mut engine = CallEngine::new(|| {});
        engine.set(Want {
            target: None,
            camera: true,
            microphone: true,
            devices: devices(FAKE, FAKE),
        });
        let frame = wait("own picture", || engine.take_preview());
        assert_eq!((frame.width, frame.height), (640, 480));
        wait("a level", || (engine.level() > 0.3).then_some(()));
        engine.list_devices();
        // The names depend on the computer. The answer must come.
        let _ = wait("the devices", || engine.devices());
    }

    #[test]
    fn the_meter_goes_from_silence_to_full() {
        assert!(loudness(&[]) <= f32::EPSILON);
        assert!(loudness(&[0; 960]) <= f32::EPSILON);
        assert!(loudness(&[i16::MAX; 960]) > 0.99);
        let quiet = loudness(&[300; 960]);
        assert!(quiet > 0.2 && quiet < 0.5, "{quiet}");
    }

    #[test]
    fn the_video_clock_wraps() {
        assert_eq!(ticks(Duration::from_secs(1)), CALL_VIDEO_CLOCK);
        assert_eq!(ticks(Duration::from_secs(60_000)), 1_105_032_704);
    }
}
