//! One call: orders from the app on one side, ntgcalls on the other. The
//! library opens the microphone and the speaker. The pictures come from the
//! app and go to it through a [`PictureLink`].

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use ntgcalls::{
    AudioDescription, ConnectionState, DeviceInfo, FrameData, MediaDescription, MediaSource,
    NTgCalls, RTCServer, StreamDevice, StreamMode, StreamStatus, VideoDescription, VideoRotation,
};
use thinwire_ipc::{
    CALL_PIPE_VERSION, CallBytes, CallOrder, CallProtocol, CallReport, CallServer, CallServerKind,
    CallSound, CallStart, FrameReader, PictureLink, write_line,
};
use tokio::io::BufReader;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

/// The process has one call, so the number is only a key in the library.
const CALL: i64 = 1;
/// The rate of the devices: the rate of the codec of a call.
const RATE: u32 = 48_000;
const CHANNELS: u8 = 1;
/// The most that the camera of this side sends. The app gives less.
const CAMERA: (i16, i16, u8) = (1280, 720, 30);
/// The library ends its call in this time, or the process ends without it.
const STOP_LIMIT: Duration = Duration::from_secs(2);
/// The last report goes out in this time.
const LAST_REPORT: Duration = Duration::from_millis(500);
/// A tone of the test mode is louder than this.
const TONE_LEVEL: u16 = 2_000;

/// Exit codes.
const OK: i32 = 0;
const BAD_LINE: i32 = 4;
const LIBRARY: i32 = 6;

/// The callback of the library has the file too. It comes with the start.
type Pictures = Arc<OnceLock<PictureLink>>;

enum Event {
    Order(CallOrder),
    /// The app closed the pipe.
    AppGone,
    BadLine,
    /// The connection of the call broke.
    Broken,
}

pub(crate) async fn run(test_tone: bool) -> i32 {
    let (reports, outbox) = unbounded_channel();
    let (events, mut inbox) = unbounded_channel();
    let writer = tokio::task::spawn_local(write_reports(outbox));
    let protocol = match NTgCalls::get_protocol() {
        Ok(protocol) => protocol,
        Err(error) => return library_failed("protocol", &error),
    };
    let _ = reports.send(CallReport::Hello {
        version: CALL_PIPE_VERSION,
        protocol: CallProtocol {
            min_layer: protocol.min_layer,
            max_layer: protocol.max_layer,
            udp_p2p: protocol.udp_p2p,
            udp_reflector: protocol.udp_reflector,
            library_versions: protocol.library_versions,
        },
    });
    let pictures = Pictures::default();
    let library = library(&reports, &events, &pictures);
    let clock = Instant::now();
    let mut devices = Devices::default();
    tokio::task::spawn_local(read_orders(events));

    let mut started = false;
    let mut tone = 0_u32;
    let mut tick = tokio::time::interval(Duration::from_millis(10));
    let code = loop {
        let event = tokio::select! {
            event = inbox.recv() => event,
            _ = tick.tick(), if test_tone && started => {
                send_tone(&library, &mut tone).await;
                continue;
            }
        };
        let order = match event {
            Some(Event::Order(order)) => order,
            Some(Event::AppGone) | None => break OK,
            Some(Event::BadLine) => break BAD_LINE,
            Some(Event::Broken) => {
                let _ = reports.send(CallReport::Failed);
                break OK;
            }
        };
        let result = match order {
            CallOrder::Stop => break OK,
            CallOrder::Start(_) if started => break BAD_LINE,
            CallOrder::Start(start) => {
                started = true;
                let sound = start.sound.clone();
                devices.pictures = start.pictures.as_deref().is_some_and(|path| {
                    PictureLink::open(path)
                        .inspect_err(|error| tracing::warn!(kind = ?error.kind(), "no pictures"))
                        .is_ok_and(|link| pictures.set(link).is_ok())
                });
                if let Err(error) = connect(&library, start).await {
                    let _ = reports.send(CallReport::Failed);
                    break library_failed("start", &error);
                }
                devices.find(&sound, test_tone).await;
                devices.open(&library, &reports).await;
                Ok(())
            }
            // The app sends nothing else before the start.
            _ if !started => Ok(()),
            CallOrder::Signal(data) => library.send_signaling_data(CALL, &data.0).await,
            CallOrder::Muted(true) => library.mute(CALL).await.map(drop),
            CallOrder::Muted(false) => library.unmute(CALL).await.map(drop),
            CallOrder::Sound(sound) => {
                devices.find(&sound, test_tone).await;
                devices.open(&library, &reports).await;
                Ok(())
            }
            CallOrder::Camera(on) => {
                devices.camera = on && devices.pictures;
                devices.set(&library, StreamMode::Capture).await
            }
            CallOrder::Picture(number) => {
                if devices.camera
                    && let Some(picture) = pictures.get().and_then(|link| link.read(number))
                {
                    send_picture(&library, &picture, clock).await
                } else {
                    Ok(())
                }
            }
        };
        if let Err(error) = result {
            // One lost signal does not end a call. The connection does.
            tracing::warn!(kind = ?error.kind, "ntgcalls refused an order");
        }
    };
    if started {
        let _ = tokio::time::timeout(STOP_LIMIT, library.stop(CALL)).await;
    }
    // The callbacks have a sender too. With the library gone, the writer
    // ends after the last report.
    drop((library, reports));
    let _ = tokio::time::timeout(LAST_REPORT, writer).await;
    code
}

/// The message of the library can have an address, so only the kind goes to
/// the log.
fn library_failed(step: &'static str, error: &ntgcalls::Error) -> i32 {
    tracing::error!(step, kind = ?error.kind, "ntgcalls failed");
    LIBRARY
}

/// The callbacks come on threads of the library, so they only fill queues.
fn library(
    reports: &UnboundedSender<CallReport>,
    events: &UnboundedSender<Event>,
    pictures: &Pictures,
) -> NTgCalls {
    let mut library = NTgCalls::new();
    let out = reports.clone();
    library.on_signaling_data(move |_, data| {
        let _ = out.send(CallReport::Signal(CallBytes(data)));
    });
    let (out, broken) = (reports.clone(), events.clone());
    library.on_connection_change(move |_, info| match info.state {
        ConnectionState::Connecting => {}
        ConnectionState::Connected => {
            let _ = out.send(CallReport::Connected);
        }
        ConnectionState::Failed | ConnectionState::Timeout | ConnectionState::Closed => {
            let _ = broken.send(Event::Broken);
        }
    });
    let out = reports.clone();
    library.on_remote_source_change(move |_, source| {
        let on = matches!(source.state, StreamStatus::Active);
        let report = match source.device {
            StreamDevice::Microphone => CallReport::PeerMuted(!on),
            StreamDevice::Camera => CallReport::PeerCamera(on),
            StreamDevice::Speaker | StreamDevice::Screen => return,
        };
        let _ = out.send(report);
    });
    // Sound comes here only in the test mode: a real speaker takes it.
    let (out, pictures) = (reports.clone(), Arc::clone(pictures));
    let heard = Arc::new(AtomicBool::new(false));
    library.on_frames(move |_, mode, device, frames| {
        if !matches!(mode, StreamMode::Playback) {
            return;
        }
        if matches!(device, StreamDevice::Camera) {
            // Only the newest picture is of use.
            if let (Some(link), Some(frame)) = (pictures.get(), frames.last()) {
                let info = &frame.frame_data;
                let (width, height) = (info.width.into(), info.height.into());
                // A picture that is too large does not cross.
                if let Ok(number) = link.write(width, height, turns(info.rotation), &frame.data) {
                    let _ = out.send(CallReport::Picture(number));
                }
            }
            return;
        }
        let loud = |bytes: &[u8]| {
            let samples = bytes.as_chunks::<2>().0.iter();
            samples
                .map(|pair| i16::from_le_bytes(*pair).unsigned_abs())
                .any(|level| level > TONE_LEVEL)
        };
        if frames.iter().any(|frame| loud(&frame.data)) && !heard.swap(true, Ordering::Relaxed) {
            tracing::info!("the test tone came back");
        }
    });
    library
}

async fn write_reports(mut outbox: UnboundedReceiver<CallReport>) {
    let mut stdout = tokio::io::stdout();
    while let Some(report) = outbox.recv().await {
        if write_line(&mut stdout, &report).await.is_err() {
            return;
        }
    }
}

async fn read_orders(events: UnboundedSender<Event>) {
    let mut lines = FrameReader::new(BufReader::new(tokio::io::stdin()));
    loop {
        let event = match lines.next().await {
            Ok(Some(order)) => Event::Order(order),
            Ok(None) => Event::AppGone,
            Err(error) => {
                tracing::error!(%error, "the app sent a bad line");
                Event::BadLine
            }
        };
        let last = !matches!(event, Event::Order(_));
        if events.send(event).is_err() || last {
            return;
        }
    }
}

async fn connect(library: &NTgCalls, start: CallStart) -> ntgcalls::Result<()> {
    library.create_p2p_call(CALL).await?;
    library
        .skip_exchange(CALL, &start.key.0, start.outbound)
        .await?;
    let servers: Vec<_> = start.servers.into_iter().map(server).collect();
    let custom = Some(start.custom_parameters.as_str()).filter(|text| !text.is_empty());
    library
        .connect_p2p(CALL, &servers, &start.versions, start.p2p, custom)
        .await
}

/// What the call has open. ntgcalls takes the whole set for each change, and
/// a device that did not change stays open.
#[derive(Default)]
struct Devices {
    microphone: Option<AudioDescription>,
    speaker: Option<AudioDescription>,
    /// The app shows pictures and can send them.
    pictures: bool,
    camera: bool,
}

impl Devices {
    async fn find(&mut self, sound: &CallSound, test_tone: bool) {
        (self.microphone, self.speaker) = (None, None);
        if test_tone {
            (self.microphone, self.speaker) = (Some(external()), Some(external()));
            return;
        }
        // It asks the sound server, so it does not run on this thread.
        let found = tokio::task::spawn_blocking(NTgCalls::get_media_devices).await;
        let Ok(Ok(found)) = found else {
            tracing::warn!("the sound devices are not known");
            return;
        };
        self.microphone = choose(&found.microphone, sound.microphone.as_deref(), true);
        self.speaker = choose(&found.speaker, sound.speaker.as_deref(), false);
    }

    /// Open everything. A device that does not open does not end the call:
    /// the user can choose another one.
    async fn open(&self, library: &NTgCalls, reports: &UnboundedSender<CallReport>) {
        let mut whole = self.microphone.is_some() && self.speaker.is_some();
        for mode in [StreamMode::Capture, StreamMode::Playback] {
            if let Err(error) = self.set(library, mode).await {
                tracing::warn!(?mode, kind = ?error.kind, "a sound device did not open");
                whole = false;
            }
        }
        if !whole {
            let _ = reports.send(CallReport::NoSound);
        }
    }

    async fn set(&self, library: &NTgCalls, mode: StreamMode) -> ntgcalls::Result<()> {
        // For ntgcalls the sound of the other side is its microphone.
        let (sound, camera) = if matches!(mode, StreamMode::Capture) {
            (&self.microphone, self.camera.then(|| pictures(CAMERA)))
        } else {
            // With no size, each picture keeps the size of the sender.
            (&self.speaker, self.pictures.then(|| pictures((0, 0, 0))))
        };
        let sources = MediaDescription {
            microphone: sound.clone(),
            speaker: None,
            camera,
            screen: None,
        };
        library.set_stream_sources(CALL, mode, &sources).await
    }
}

fn pictures((width, height, fps): (i16, i16, u8)) -> VideoDescription {
    VideoDescription {
        media_source: MediaSource::External,
        width,
        height,
        fps,
        input: String::new(),
        keep_open: true,
    }
}

async fn send_picture(
    library: &NTgCalls,
    picture: &thinwire_ipc::Picture,
    clock: Instant,
) -> ntgcalls::Result<()> {
    let info = FrameData {
        absolute_capture_timestamp_ms: i64::try_from(clock.elapsed().as_millis()).unwrap_or(0),
        rotation: VideoRotation::VideoRotation0,
        width: u16::try_from(picture.width).unwrap_or(0),
        height: u16::try_from(picture.height).unwrap_or(0),
    };
    library
        .send_external_frame(CALL, StreamDevice::Camera, &picture.data, &info)
        .await
}

/// Quarter turns clockwise.
const fn turns(rotation: VideoRotation) -> u8 {
    match rotation {
        VideoRotation::VideoRotation0 => 0,
        VideoRotation::VideoRotation90 => 1,
        VideoRotation::VideoRotation180 => 2,
        VideoRotation::VideoRotation270 => 3,
    }
}

fn description(media_source: MediaSource, input: String) -> AudioDescription {
    AudioDescription {
        media_source,
        sample_rate: RATE,
        channel_count: CHANNELS,
        input,
        keep_open: true,
    }
}

fn external() -> AudioDescription {
    description(MediaSource::External, String::new())
}

/// The device with this name, else the default one. "Monitor of ..." is the
/// sound of a speaker, so it is a microphone only when the user chose it.
fn choose(found: &[DeviceInfo], name: Option<&str>, microphone: bool) -> Option<AudioDescription> {
    let named = found.iter().find(|device| Some(&*device.name) == name);
    let device = |input: &str| description(MediaSource::Device, input.to_owned());
    if let Some(named) = named {
        return Some(device(&named.metadata));
    }
    let first = found
        .iter()
        .find(|device| !device.name.starts_with("Monitor of "))?;
    // PulseAudio and PipeWire have a name for the default device. The other
    // sound systems list the devices, and the first one is the choice.
    let pulse = first.metadata.contains("\"alsa_") || first.metadata.contains("\"bluez_");
    if cfg!(target_os = "linux") && pulse {
        let id = if microphone {
            "@DEFAULT_SOURCE@"
        } else {
            "@DEFAULT_SINK@"
        };
        return Some(device(&format!(
            "{{\"is_microphone\":{microphone},\"id\":\"{id}\"}}"
        )));
    }
    Some(device(&first.metadata))
}

/// 10 ms of a tone of 440 Hz.
async fn send_tone(library: &NTgCalls, at: &mut u32) {
    let bytes: Vec<u8> = (0..RATE / 100)
        .flat_map(|_| {
            let time = f64::from(*at) / f64::from(RATE);
            *at = (*at + 1) % RATE;
            let level = (time * 440.0 * std::f64::consts::TAU).sin() * 12_000.0;
            (level as i16).to_le_bytes()
        })
        .collect();
    let info = FrameData {
        absolute_capture_timestamp_ms: 0,
        rotation: VideoRotation::VideoRotation0,
        width: 0,
        height: 0,
    };
    let _ = library
        .send_external_frame(CALL, StreamDevice::Microphone, &bytes, &info)
        .await;
}

fn server(server: CallServer) -> RTCServer {
    let mut out = RTCServer {
        id: server.id,
        ipv4: server.ipv4,
        ipv6: server.ipv6,
        port: server.port,
        username: String::new(),
        password: String::new(),
        turn: false,
        stun: false,
        tcp: false,
        peer_tag: Vec::new(),
    };
    match server.kind {
        CallServerKind::Reflector { peer_tag, tcp } => {
            out.peer_tag = peer_tag.0;
            out.tcp = tcp;
        }
        CallServerKind::WebRtc {
            username,
            password,
            turn,
            stun,
        } => {
            out.username = username;
            out.password = password;
            out.turn = turn;
            out.stun = stun;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(devices: &[(&str, &str)]) -> Vec<DeviceInfo> {
        let device = |(name, metadata): &(&str, &str)| DeviceInfo {
            name: (*name).into(),
            metadata: (*metadata).into(),
        };
        devices.iter().map(device).collect()
    }

    #[test]
    fn a_named_device_wins_and_a_monitor_is_never_the_default() {
        let devices = found(&[
            ("Monitor of Speaker", r#"{"id":"hw-monitor"}"#),
            ("Headset", r#"{"id":"hw-headset"}"#),
        ]);
        let input = |name| choose(&devices, name, true).map(|chosen| chosen.input);
        assert_eq!(
            input(Some("Headset")).as_deref(),
            Some(r#"{"id":"hw-headset"}"#)
        );
        // An unplugged device gives the default one.
        assert_eq!(
            input(Some("Gone")).as_deref(),
            Some(r#"{"id":"hw-headset"}"#)
        );
        assert_eq!(input(None).as_deref(), Some(r#"{"id":"hw-headset"}"#));
        assert!(choose(&devices[..1], None, true).is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_sound_server_chooses_its_default() {
        let devices = found(&[("Headset", r#"{"id":"alsa_input.usb"}"#)]);
        let input = choose(&devices, None, true).expect("device").input;
        assert_eq!(input, r#"{"is_microphone":true,"id":"@DEFAULT_SOURCE@"}"#);
    }
}
