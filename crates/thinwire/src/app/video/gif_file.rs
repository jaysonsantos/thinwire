//! One `.gif` file (`image/gif`), decoded in Rust.
//!
//! GStreamer has a GIF decoder only in libav, which the macOS app does not
//! ship. So a thread of the file decodes it, one picture at a time and at
//! the pace that the file says, and starts it again at its end. The thread
//! keeps only the newest picture, and it ends with this value.

use std::io::{BufRead, Read, Seek};
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use image::{AnimationDecoder, ImageDecoder};

use super::player::{Frame, MAX_SIDE, PlayState};

/// A picture time below this is no real time: many files say 0. Browsers
/// then use [`DEFAULT_DELAY`].
const MIN_DELAY: Duration = Duration::from_millis(20);
const DEFAULT_DELAY: Duration = Duration::from_millis(100);

/// The most memory that the decoder takes for one file.
const MAX_ALLOC: u64 = 256 * 1024 * 1024;

struct State {
    latest: Option<Frame>,
    play: PlayState,
    /// The value is gone: the thread ends.
    closed: bool,
}

struct Shared {
    state: Mutex<State>,
    changed: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Wait until `due`. A pause adds its own time. `None`: the thread ends.
    fn wait(&self, mut due: Instant) -> Option<Instant> {
        let mut state = self.lock();
        loop {
            if state.closed {
                return None;
            }
            let now = Instant::now();
            if state.play == PlayState::Paused {
                let left = due.saturating_duration_since(now);
                state = self
                    .changed
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner);
                due = Instant::now() + left;
            } else if now >= due {
                return Some(now);
            } else {
                state = self
                    .changed
                    .wait_timeout(state, due - now)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0;
            }
        }
    }
}

/// How one round of the file ended.
enum Round {
    /// The number of pictures.
    Pictures(usize),
    Closed,
}

pub(super) struct GifFile {
    shared: Arc<Shared>,
}

/// The file is a GIF by its first bytes, whatever its name is.
pub(super) fn is_gif_file(path: &Path) -> bool {
    let mut head = [0; 6];
    std::fs::File::open(path)
        .and_then(|mut file| file.read_exact(&mut head))
        .is_ok()
        && (&head == b"GIF87a" || &head == b"GIF89a")
}

impl GifFile {
    /// Start to play the file at `path`. `on_frame` runs on the thread of the
    /// file after each new picture and after a failure. `None`: the system
    /// gave no thread.
    pub(super) fn open(path: &Path, on_frame: impl Fn() + Send + 'static) -> Option<Self> {
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                latest: None,
                play: PlayState::Playing,
                closed: false,
            }),
            changed: Condvar::new(),
        });
        let worker = Arc::clone(&shared);
        let path = path.to_path_buf();
        std::thread::Builder::new()
            .name("thinwire-gif".into())
            .spawn(move || play(&path, &worker, &on_frame))
            .ok()?;
        Some(Self { shared })
    }

    /// The newest picture since the last call, if one came.
    pub(super) fn take_frame(&self) -> Option<Frame> {
        self.shared.lock().latest.take()
    }

    pub(super) fn state(&self) -> PlayState {
        self.shared.lock().play
    }

    pub(super) fn set_playing(&self, playing: bool) {
        let mut state = self.shared.lock();
        let next = match (state.play, playing) {
            (PlayState::Playing, false) => PlayState::Paused,
            (PlayState::Paused, true) => PlayState::Playing,
            _ => return,
        };
        state.play = next;
        drop(state);
        self.shared.changed.notify_all();
    }
}

impl Drop for GifFile {
    fn drop(&mut self) {
        self.shared.lock().closed = true;
        self.shared.changed.notify_all();
    }
}

fn play(path: &Path, shared: &Shared, on_frame: &impl Fn()) {
    let mut due = Instant::now();
    loop {
        let round = std::fs::File::open(path)
            .ok()
            .and_then(|file| round(std::io::BufReader::new(file), shared, on_frame, &mut due));
        match round {
            Some(Round::Closed) => return,
            // A file with one picture is still: it needs no thread.
            Some(Round::Pictures(1)) => return,
            Some(Round::Pictures(count)) if count > 1 => {}
            _ => {
                // The error text can name the path. It stays out.
                tracing::warn!("a GIF could not be read");
                shared.lock().play = PlayState::Failed;
                on_frame();
                return;
            }
        }
    }
}

/// Show each picture of the file one time. A file that ends too early shows
/// the pictures that it has. `None`: the file is not a GIF, or it is too
/// large.
fn round(
    file: impl BufRead + Seek,
    shared: &Shared,
    on_frame: &impl Fn(),
    due: &mut Instant,
) -> Option<Round> {
    let mut decoder = image::codecs::gif::GifDecoder::new(file).ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_SIDE);
    limits.max_image_height = Some(MAX_SIDE);
    limits.max_alloc = Some(MAX_ALLOC);
    decoder.set_limits(limits).ok()?;
    let mut count = 0;
    for picture in decoder.into_frames().map_while(Result::ok) {
        let delay = Duration::from(picture.delay());
        let delay = if delay < MIN_DELAY {
            DEFAULT_DELAY
        } else {
            delay
        };
        let picture = picture.into_buffer();
        let Some(now) = shared.wait(*due) else {
            return Some(Round::Closed);
        };
        // A slow decode does not make the next pictures run faster.
        *due = now + delay;
        shared.lock().latest = Some(Frame {
            width: picture.width(),
            height: picture.height(),
            rgba: picture.into_raw(),
        });
        on_frame();
        count += 1;
    }
    Some(Round::Pictures(count))
}

#[cfg(test)]
pub(super) mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    /// A GIF of 8x4 pixels with one picture for each color, 30 ms each.
    pub(in crate::app::video) fn gif_bytes(colors: &[[u8; 3]]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut encoder = image::codecs::gif::GifEncoder::new(&mut out);
        for [r, g, b] in colors {
            let picture = image::RgbaImage::from_pixel(8, 4, image::Rgba([*r, *g, *b, 255]));
            let delay = image::Delay::from_saturating_duration(Duration::from_millis(30));
            encoder
                .encode_frame(image::Frame::from_parts(picture, 0, 0, delay))
                .expect("a picture");
        }
        drop(encoder);
        out
    }

    struct File(std::path::PathBuf);

    impl File {
        fn new(name: &str, bytes: &[u8]) -> Self {
            let path = std::env::temp_dir()
                .join(format!("thinwire-gif-file-{}-{name}", std::process::id()));
            std::fs::write(&path, bytes).expect("write");
            Self(path)
        }
    }

    impl Drop for File {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    fn until(mut done: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if done() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        false
    }

    /// The pictures come in order, again and again. A pause stops them. The
    /// thread ends with the value.
    #[test]
    fn a_gif_file_plays_again_and_again() {
        const RED: [u8; 3] = [255, 0, 0];
        const BLUE: [u8; 3] = [0, 0, 255];
        let file = File::new("loop", &gif_bytes(&[RED, BLUE]));
        assert!(is_gif_file(&file.0));
        let frames = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&frames);
        let gif = GifFile::open(&file.0, move || {
            count.fetch_add(1, Ordering::SeqCst);
        })
        .expect("a thread");
        let mut seen: Vec<[u8; 3]> = Vec::new();
        assert!(until(|| {
            if let Some(frame) = gif.take_frame() {
                assert_eq!((frame.width, frame.height), (8, 4));
                assert_eq!(frame.rgba.len(), 8 * 4 * 4);
                let color = [frame.rgba[0], frame.rgba[1], frame.rgba[2]];
                if seen.last() != Some(&color) {
                    seen.push(color);
                }
            }
            seen.len() >= 5
        }));
        assert!(seen.contains(&RED) && seen.contains(&BLUE));

        gif.set_playing(false);
        assert_eq!(gif.state(), PlayState::Paused);
        std::thread::sleep(Duration::from_millis(100));
        let still = frames.load(Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(
            frames.load(Ordering::SeqCst),
            still,
            "no picture in a pause"
        );
        gif.set_playing(true);
        assert!(until(|| frames.load(Ordering::SeqCst) > still));

        let shared = Arc::downgrade(&gif.shared);
        drop(gif);
        assert!(until(|| shared.strong_count() == 0), "the thread ended");
    }

    /// A GIF with one picture shows it, and its thread ends. A broken GIF
    /// fails. Another file is no GIF.
    #[test]
    fn a_still_gif_stays_and_a_broken_one_fails() {
        let still = File::new("still", &gif_bytes(&[[0, 255, 0]]));
        let gif = GifFile::open(&still.0, || {}).expect("a thread");
        assert!(until(|| Arc::strong_count(&gif.shared) == 1));
        assert!(gif.take_frame().is_some());
        assert_eq!(gif.state(), PlayState::Playing);

        let broken = File::new("broken", b"GIF89a and nothing more");
        assert!(is_gif_file(&broken.0));
        let gif = GifFile::open(&broken.0, || {}).expect("a thread");
        assert!(until(|| gif.state() == PlayState::Failed));

        let clip = File::new("clip", include_bytes!("fixtures/clip.mp4"));
        assert!(!is_gif_file(&clip.0));
        assert!(!is_gif_file(Path::new("/no/such/file.gif")));
    }
}
