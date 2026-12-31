//! One video file, played with GStreamer (ADR 0015).
//!
//! `playbin` reads the file, plays its sound through the audio sink of the
//! platform, and keeps the picture in time with it. An `appsink` gets each
//! frame as RGBA. The callback keeps the newest frame and asks the UI to
//! paint again. The UI thread never waits on GStreamer.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;
use gstreamer_video::prelude::*;

/// One decoded picture, with rows packed: four bytes for each pixel.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Frame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

impl std::fmt::Debug for Frame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Frame({}x{})", self.width, self.height)
    }
}

/// What the player does now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PlayState {
    Playing,
    Paused,
    /// The end of the file. Play starts it again from the start.
    Ended,
    /// GStreamer could not play the file. The log has the class, no path.
    Failed,
}

/// The player could not start. It holds no path and no GStreamer text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VideoError {
    /// GStreamer or one of its elements is not installed.
    Unavailable,
    /// The file did not start to play.
    NotPlayable,
}

/// The largest picture the player keeps, in pixels for each side. A larger
/// frame is dropped, so a bad file does not fill the memory.
pub(crate) const MAX_SIDE: u32 = 4096;

/// The shortest round of a clip that plays again and again. A file with one
/// picture and no length would start again without a pause.
const MIN_ROUND: Duration = Duration::from_millis(100);

/// The parts of `playbin` that a clip with no sound uses. With no `audio`,
/// it never opens a sound device.
const SILENT_FLAGS: &str = "video+soft-colorbalance+deinterlace";

/// Longest wait until a clip is ready to play. GStreamer can lose the error
/// of a file that it cannot read, and the clip then waits with no end.
const START_LIMIT: Duration = Duration::from_secs(8);

pub(crate) struct VideoPlayer {
    playbin: gst::Element,
    latest: Arc<Mutex<Option<Frame>>>,
    state: PlayState,
    /// The start of the clip, until it is ready to play.
    starting: Option<Instant>,
    /// The last picture of the file is out. Only a looping clip reads it.
    ended: Arc<AtomicBool>,
    /// The start of this round of a clip that plays again and again.
    round: Option<Instant>,
}

impl std::fmt::Debug for VideoPlayer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VideoPlayer")
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

impl VideoPlayer {
    /// Start to play the file at `path`. `on_frame` runs on a GStreamer
    /// thread after each new frame: it asks the UI to paint again.
    pub(crate) fn open(
        path: &Path,
        on_frame: impl Fn() + Send + Sync + 'static,
    ) -> Result<Self, VideoError> {
        Self::open_with(path, None, on_frame)
    }

    /// Start a GIF: it has no sound, and [`Self::poll`] starts it again at
    /// its end.
    pub(crate) fn open_gif(
        path: &Path,
        on_frame: impl Fn() + Send + Sync + 'static,
    ) -> Result<Self, VideoError> {
        let mut player = Self::start(path, on_frame, |playbin| {
            playbin.set_property_from_str("flags", SILENT_FLAGS);
            Ok(())
        })?;
        player.round = Some(Instant::now());
        Ok(player)
    }

    /// As [`Self::open`]. `audio_sink` replaces the audio sink of the
    /// platform: a test plays no sound.
    pub(crate) fn open_with(
        path: &Path,
        audio_sink: Option<&str>,
        on_frame: impl Fn() + Send + Sync + 'static,
    ) -> Result<Self, VideoError> {
        Self::start(path, on_frame, |playbin| {
            if let Some(name) = audio_sink {
                let audio = gst::ElementFactory::make(name)
                    .build()
                    .map_err(|_| VideoError::Unavailable)?;
                playbin.set_property("audio-sink", &audio);
            }
            Ok(())
        })
    }

    /// Play the file at `path`. `sound` sets the audio side of the `playbin`
    /// before it starts.
    fn start(
        path: &Path,
        on_frame: impl Fn() + Send + Sync + 'static,
        sound: impl FnOnce(&gst::Element) -> Result<(), VideoError>,
    ) -> Result<Self, VideoError> {
        init()?;
        let uri = gst::glib::filename_to_uri(path, None).map_err(|_| VideoError::NotPlayable)?;
        let playbin = gst::ElementFactory::make("playbin")
            .property("uri", uri.as_str())
            .build()
            .map_err(|_| VideoError::Unavailable)?;
        let caps = gst_video::VideoCapsBuilder::new()
            .format(gst_video::VideoFormat::Rgba)
            .build();
        let sink = gst_app::AppSink::builder()
            .caps(&caps)
            .max_buffers(2)
            .drop(true)
            .build();
        let latest = Arc::new(Mutex::new(None));
        let slot = Arc::clone(&latest);
        let ended = Arc::new(AtomicBool::new(false));
        let end = Arc::clone(&ended);
        let on_frame = Arc::new(on_frame);
        let on_end = Arc::clone(&on_frame);
        sink.set_callbacks(
            gst_app::AppSinkCallbacks::builder()
                .new_sample(move |sink| {
                    let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                    if let Some(frame) = frame_of(&sample) {
                        *slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(frame);
                        on_frame();
                    }
                    Ok(gst::FlowSuccess::Ok)
                })
                .eos(move |_| {
                    end.store(true, Ordering::Release);
                    on_end();
                })
                .build(),
        );
        playbin.set_property("video-sink", &sink);
        sound(&playbin)?;
        playbin
            .set_state(gst::State::Playing)
            .map_err(|_| VideoError::NotPlayable)?;
        Ok(Self {
            playbin,
            latest,
            state: PlayState::Playing,
            starting: Some(Instant::now()),
            ended,
            round: None,
        })
    }

    /// The newest frame since the last call, if one came.
    pub(crate) fn take_frame(&self) -> Option<Frame> {
        self.latest
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }

    /// Read the end and the errors from the bus, and return the state.
    pub(crate) fn poll(&mut self) -> PlayState {
        let Some(bus) = self.playbin.bus() else {
            return self.state;
        };
        while let Some(message) = bus.pop() {
            match message.view() {
                gst::MessageView::Eos(_) if self.round.is_none() => {
                    self.state = PlayState::Ended;
                }
                gst::MessageView::Error(_) => {
                    // The GStreamer text can name the path. It stays out.
                    tracing::warn!("a video could not be played");
                    self.state = PlayState::Failed;
                }
                _ => {}
            }
        }
        self.check_start();
        if let Some(round) = self.round
            && self.state == PlayState::Playing
            && round.elapsed() >= MIN_ROUND
            && self.ended.swap(false, Ordering::AcqRel)
        {
            self.rewind();
            self.round = Some(Instant::now());
        }
        self.state
    }

    /// Fail a clip that is not ready to play after [`START_LIMIT`]. A clip
    /// with sound only gets ready too, so this does not wait for a picture.
    fn check_start(&mut self) {
        let Some(start) = self.starting else {
            return;
        };
        let (_, reached, _) = self.playbin.state(gst::ClockTime::ZERO);
        if reached >= gst::State::Paused {
            self.starting = None;
        } else if self.state == PlayState::Playing && start.elapsed() >= START_LIMIT {
            self.starting = None;
            tracing::warn!("a video did not start in time");
            self.state = PlayState::Failed;
        }
    }

    /// Pause the clip, or play it from where it is.
    pub(crate) fn set_playing(&mut self, playing: bool) {
        let now = match self.state {
            PlayState::Playing => true,
            PlayState::Paused => false,
            PlayState::Ended | PlayState::Failed => return,
        };
        if now != playing {
            self.toggle();
        }
    }

    fn rewind(&self) {
        let _ = self.playbin.seek_simple(
            gst::SeekFlags::FLUSH | gst::SeekFlags::KEY_UNIT,
            gst::ClockTime::ZERO,
        );
    }

    /// Pause a video that plays. Play a paused one. Play an ended one from
    /// the start.
    pub(crate) fn toggle(&mut self) {
        let next = match self.state {
            PlayState::Playing => PlayState::Paused,
            PlayState::Paused => PlayState::Playing,
            PlayState::Ended => {
                self.rewind();
                PlayState::Playing
            }
            PlayState::Failed => return,
        };
        let target = if next == PlayState::Playing {
            gst::State::Playing
        } else {
            gst::State::Paused
        };
        if self.playbin.set_state(target).is_ok() {
            self.state = next;
        } else {
            self.state = PlayState::Failed;
        }
    }
}

impl Drop for VideoPlayer {
    fn drop(&mut self) {
        let _ = self.playbin.set_state(gst::State::Null);
    }
}

/// The plugin folders of the Nix shell that built this binary. A release
/// build has none: it uses the plugins of the system or of its bundle.
const BUILD_PLUGIN_PATH: Option<&str> = option_env!("GST_PLUGIN_SYSTEM_PATH_1_0");

/// The plugin folder of the GStreamer runtime that a release ships, for the
/// binary at `exe`. In `Thinwire.app` the binary is in `Contents/MacOS` and
/// the plugins are in `Contents/PlugIns`. On Windows the plugins are in
/// `gstreamer-1.0` next to `thinwire.exe`. `scripts/stage-os-artifact.sh`
/// copies the runtime to these places. Linux uses the GStreamer of the system.
fn bundle_plugin_dir(exe: &Path) -> Option<std::path::PathBuf> {
    let folder = exe.parent()?;
    if cfg!(windows) {
        Some(folder.join("gstreamer-1.0"))
    } else {
        Some(folder.parent()?.join("PlugIns"))
    }
}

/// Start GStreamer one time. A local build that runs outside its Nix
/// shell does not see the shell plugins, and `playbin` is in one of them.
/// So when the environment names no plugin folder, the plugin folders of
/// the build shell are scanned. The macOS and Windows releases carry their
/// own GStreamer runtime, and its plugin folder is scanned too.
pub(crate) fn init() -> Result<(), VideoError> {
    static STARTED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let started = *STARTED.get_or_init(|| {
        if gst::init().is_err() {
            return false;
        }
        let named = [
            "GST_PLUGIN_SYSTEM_PATH_1_0",
            "GST_PLUGIN_SYSTEM_PATH",
            "GST_PLUGIN_PATH",
        ]
        .iter()
        .any(|name| std::env::var_os(name).is_some());
        if !named {
            let registry = gst::Registry::get();
            if let Some(paths) = BUILD_PLUGIN_PATH {
                for dir in std::env::split_paths(paths).filter(|dir| dir.is_dir()) {
                    registry.scan_path(&dir);
                }
            }
            if let Some(dir) = std::env::current_exe()
                .ok()
                .as_deref()
                .and_then(bundle_plugin_dir)
                .filter(|dir| dir.is_dir())
            {
                registry.scan_path(&dir);
            }
        }
        true
    });
    if started {
        Ok(())
    } else {
        Err(VideoError::Unavailable)
    }
}

/// The RGBA picture of one sample, with its rows packed.
pub(crate) fn frame_of(sample: &gst::Sample) -> Option<Frame> {
    let buffer = sample.buffer()?;
    let info = gst_video::VideoInfo::from_caps(sample.caps()?).ok()?;
    let frame = gst_video::VideoFrameRef::from_buffer_ref_readable(buffer, &info).ok()?;
    let (width, height) = (frame.width(), frame.height());
    if width == 0 || height == 0 || width > MAX_SIDE || height > MAX_SIDE {
        return None;
    }
    let stride = usize::try_from(*frame.plane_stride().first()?).ok()?;
    let row = usize::try_from(width).ok()? * 4;
    let data = frame.plane_data(0).ok()?;
    let mut rgba = Vec::with_capacity(row * usize::try_from(height).ok()?);
    for line in data.chunks(stride).take(usize::try_from(height).ok()?) {
        rgba.extend_from_slice(line.get(..row)?);
    }
    Some(Frame {
        width,
        height,
        rgba,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_release_plugins_are_found_from_the_binary() {
        let (exe, plugins) = if cfg!(windows) {
            (
                r"C:\Apps\thinwire\thinwire.exe",
                r"C:\Apps\thinwire\gstreamer-1.0",
            )
        } else {
            (
                "/Applications/Thinwire.app/Contents/MacOS/thinwire",
                "/Applications/Thinwire.app/Contents/PlugIns",
            )
        };
        assert_eq!(
            bundle_plugin_dir(Path::new(exe)).as_deref(),
            Some(Path::new(plugins))
        );
    }

    /// The clip is 0.6 s of a 64x36 test picture with a tone: H.264 and
    /// AAC in MP4, made with ffmpeg. It plays to its end with no sound.
    #[test]
    fn an_mp4_clip_plays_to_its_end() {
        plays_to_its_end("clip.mp4", include_bytes!("fixtures/clip.mp4"));
    }

    /// The same picture and tone as VP9 and Opus in WebM. The Windows job of
    /// the CI plays it with the plugins that the release ships: its runner
    /// has no graphics card that decodes H.264.
    #[test]
    fn a_webm_clip_plays_to_its_end() {
        plays_to_its_end("clip.webm", include_bytes!("fixtures/clip.webm"));
    }

    fn plays_to_its_end(name: &str, clip: &[u8]) {
        let dir = std::env::temp_dir()
            .join("thinwire-video-tests")
            .join(format!("{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join(name);
        std::fs::write(&path, clip).expect("write");
        let frames = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = Arc::clone(&frames);
        let mut player = VideoPlayer::open_with(&path, Some("fakesink"), move || {
            count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        })
        .expect("the clip starts");
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut seen = None;
        while Instant::now() < deadline {
            if let Some(frame) = player.take_frame() {
                seen = Some(frame);
            }
            if player.poll() == PlayState::Ended {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(player.poll(), PlayState::Ended, "the clip ends");
        let frame = seen.expect("a frame");
        assert_eq!((frame.width, frame.height), (64, 36));
        assert_eq!(frame.rgba.len(), 64 * 36 * 4);
        assert!(frames.load(std::sync::atomic::Ordering::SeqCst) > 1);
        player.toggle();
        assert_eq!(player.poll(), PlayState::Playing, "play starts it again");
        drop(player);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A GIF starts again at its end, with no sound device. A pause stops
    /// it, and it goes on after that.
    #[test]
    fn a_gif_plays_again_and_again() {
        let dir = std::env::temp_dir()
            .join("thinwire-video-tests")
            .join(format!("{}-gif", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("clip.mp4");
        std::fs::write(&path, include_bytes!("fixtures/clip.mp4")).expect("write");
        let frames = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = Arc::clone(&frames);
        let mut player = VideoPlayer::open_gif(&path, move || {
            count.fetch_add(1, Ordering::SeqCst);
        })
        .expect("the clip starts");
        let mut rounds = 0;
        let mut round = player.round;
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline && rounds < 3 {
            assert_eq!(player.poll(), PlayState::Playing);
            if player.round != round {
                round = player.round;
                rounds += 1;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(rounds, 3, "it starts again at each end");
        player.set_playing(false);
        assert_eq!(player.poll(), PlayState::Paused);
        std::thread::sleep(Duration::from_millis(200));
        let still = frames.load(Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(400));
        assert_eq!(frames.load(Ordering::SeqCst), still, "no frame in a pause");
        player.set_playing(true);
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline && frames.load(Ordering::SeqCst) == still {
            let _ = player.poll();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(frames.load(Ordering::SeqCst) > still);
        drop(player);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_file_that_is_not_a_video_fails() {
        let dir = std::env::temp_dir()
            .join("thinwire-video-tests")
            .join(format!("{}-bad", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("not-a-video.mp4");
        std::fs::write(&path, b"not a video").expect("write");
        let mut player = match VideoPlayer::open_with(&path, Some("fakesink"), || {}) {
            Ok(player) => player,
            Err(error) => {
                assert_eq!(error, VideoError::NotPlayable);
                return;
            }
        };
        let deadline = Instant::now() + START_LIMIT * 3;
        while Instant::now() < deadline && player.poll() != PlayState::Failed {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(player.poll(), PlayState::Failed);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// GStreamer gives no error for a clip that waits for data with no end.
    /// The time limit fails it, and not before.
    #[test]
    fn a_clip_that_never_gets_ready_fails_after_the_limit() {
        init().expect("gstreamer");
        let waits = gst::parse::launch("appsrc ! fakesink").expect("pipeline");
        waits.set_state(gst::State::Playing).expect("start");
        let mut player = VideoPlayer {
            playbin: waits,
            latest: Arc::new(Mutex::new(None)),
            state: PlayState::Playing,
            starting: Some(Instant::now()),
            ended: Arc::new(AtomicBool::new(false)),
            round: None,
        };
        assert_eq!(player.poll(), PlayState::Playing);
        player.starting = Instant::now().checked_sub(START_LIMIT);
        assert_eq!(player.poll(), PlayState::Failed);
    }
}
