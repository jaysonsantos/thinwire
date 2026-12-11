//! Link cards that the app makes itself, for a message whose protocol sent
//! no card (Settings > Chats > "Link previews").
//!
//! A drawn bubble asks [`lookup`] for the card of its first web link. The
//! first ask queues a fetch on a worker thread: the UI thread never waits on
//! the network. The worker reads the page (or the oEmbed answer of a video
//! site, see [`sites`]), then the picture, and makes it a small JPEG. The
//! answer, also a failure, stays in a memory cache by address, so a redraw
//! or a scroll does not fetch again. The fetch shows the IP address of the
//! user to the site, so the setting can turn it off.
//!
//! Only the app installs the fetcher ([`install`]). A test that draws the UI
//! with no fetcher makes no request. No log line has an address or a title.

mod meta;
mod net;
mod sites;

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, PoisonError, mpsc};

use eframe::egui;
use thinwire_protocol::{ImageBytes, LinkPreview, MessagePhoto, PhotoSize};

/// The most cards that the cache keeps. The oldest goes first.
const CACHE_CARDS: usize = 256;
/// Fetches that wait for a worker. A full queue asks again in a later frame.
const QUEUE: usize = 16;
/// Workers that fetch at the same time.
const WORKERS: usize = 2;
/// The widest picture that a card keeps, in pixels: twice the card width.
const PICTURE_MAX_SIDE: u32 = 720;
/// The largest picture that the decoder opens.
const DECODE_MAX_SIDE: u32 = 8192;
const DECODE_MAX_BYTES: u64 = 128 * 1024 * 1024;

/// The work of one fetch: from an address to a card. The app uses
/// [`fetch`]. A test gives its own.
pub(crate) type FetchFn = dyn Fn(&str) -> Option<LinkPreview> + Send + Sync;

enum Entry {
    Waiting,
    Ready(Arc<LinkPreview>),
    Failed,
}

struct Cache {
    entries: HashMap<String, Entry>,
    order: VecDeque<String>,
}

impl Cache {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    fn put(&mut self, url: &str, entry: Entry) {
        if self.entries.insert(url.to_owned(), entry).is_none() {
            self.order.push_back(url.to_owned());
        }
        while self.order.len() > CACHE_CARDS {
            if let Some(old) = self.order.pop_front() {
                self.entries.remove(&old);
            }
        }
    }

    fn forget(&mut self, url: &str) {
        self.entries.remove(url);
        self.order.retain(|known| known != url);
    }
}

/// The cache and the queue of the workers.
struct Fetcher {
    cache: Mutex<Cache>,
    queue: mpsc::SyncSender<String>,
}

fn fetcher_id() -> egui::Id {
    egui::Id::unique("thinwire-link-preview-fetcher")
}

/// Start the workers for this window. The app calls it one time.
pub(crate) fn install(ctx: &egui::Context) {
    install_with(ctx, Arc::new(fetch));
}

/// As [`install`], with the fetch of a test.
pub(crate) fn install_with(ctx: &egui::Context, work: Arc<FetchFn>) {
    let (queue, jobs) = mpsc::sync_channel::<String>(QUEUE);
    let fetcher = Arc::new(Fetcher {
        cache: Mutex::new(Cache::new()),
        queue,
    });
    let jobs = Arc::new(Mutex::new(jobs));
    for index in 0..WORKERS {
        let jobs = Arc::clone(&jobs);
        let fetcher = Arc::downgrade(&fetcher);
        let work = Arc::clone(&work);
        let wake = ctx.clone();
        let spawned = std::thread::Builder::new()
            .name(format!("thinwire-link-{index}"))
            .spawn(move || {
                loop {
                    let next = jobs.lock().unwrap_or_else(PoisonError::into_inner).recv();
                    let Ok(url) = next else {
                        return;
                    };
                    let card = work(&url);
                    let Some(fetcher) = fetcher.upgrade() else {
                        return;
                    };
                    let entry = match card {
                        Some(card) => Entry::Ready(Arc::new(card)),
                        None => Entry::Failed,
                    };
                    fetcher
                        .cache
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .put(&url, entry);
                    wake.request_repaint();
                }
            });
        if spawned.is_err() {
            tracing::warn!("link preview worker did not start");
        }
    }
    ctx.data_mut(|data| data.insert_temp(fetcher_id(), fetcher));
}

/// The card of `url`, when a fetch made one. The first ask queues the
/// fetch. With no fetcher, or for an address that is not `http` or
/// `https`, it is always `None`.
pub(crate) fn lookup(ctx: &egui::Context, url: &str) -> Option<Arc<LinkPreview>> {
    let fetcher: Arc<Fetcher> = ctx.data(|data| data.get_temp(fetcher_id()))?;
    let mut cache = fetcher.cache.lock().unwrap_or_else(PoisonError::into_inner);
    match cache.entries.get(url) {
        Some(Entry::Ready(card)) => return Some(Arc::clone(card)),
        Some(Entry::Waiting | Entry::Failed) => return None,
        None => {}
    }
    if !is_web(url) {
        cache.put(url, Entry::Failed);
        return None;
    }
    cache.put(url, Entry::Waiting);
    if fetcher.queue.try_send(url.to_owned()).is_err() {
        // The queue is full: a later frame asks again.
        cache.forget(url);
    }
    None
}

fn is_web(url: &str) -> bool {
    url::Url::parse(url).is_ok_and(|parsed| matches!(parsed.scheme(), "http" | "https"))
}

/// Make the card of `url` from the network. `None` when the page, the
/// answer, or the address does not give a title or a picture.
fn fetch(url: &str) -> Option<LinkPreview> {
    let parsed = url::Url::parse(url).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    let video_url = sites::is_video_url(&parsed);
    let card = match sites::plan(&parsed) {
        sites::Plan::OEmbed { endpoint } => {
            let agent = net::agent(sites::PAGE_AGENT);
            let (_, json) = net::text(&agent, &endpoint, &["application/json", "text/json"])?;
            let answer = sites::oembed(&json)?;
            let photo = answer
                .thumbnail_url
                .as_deref()
                .and_then(|image| picture(&agent, image));
            LinkPreview {
                url: url.to_owned(),
                site_name: answer.provider_name,
                title: answer.title,
                description: answer.author_name,
                photo,
                is_video: video_url || answer.kind == "video",
            }
        }
        sites::Plan::Page { agent } => {
            let agent = net::agent(agent);
            let (final_url, html) =
                net::text(&agent, url, &["text/html", "application/xhtml+xml"])?;
            let page = meta::parse(&html);
            let base = url::Url::parse(&final_url).unwrap_or(parsed);
            let photo = page
                .image
                .as_deref()
                .and_then(|image| base.join(image).ok())
                .filter(|image| matches!(image.scheme(), "http" | "https"))
                .and_then(|image| picture(&agent, image.as_str()));
            let is_video = video_url || page.is_video();
            LinkPreview {
                url: url.to_owned(),
                site_name: page.site_name,
                title: page.title,
                description: page.description,
                photo,
                is_video,
            }
        }
    }
    .trimmed();
    (!card.is_empty()).then_some(card)
}

/// The picture at `url`, made a JPEG of at most [`PICTURE_MAX_SIDE`].
fn picture(agent: &ureq::Agent, url: &str) -> Option<MessagePhoto> {
    let bytes = net::image(agent, url)?;
    small_jpeg(&bytes)
}

/// Decodes `bytes` with size limits and makes a JPEG of at most
/// [`PICTURE_MAX_SIDE`] wide or high.
fn small_jpeg(bytes: &[u8]) -> Option<MessagePhoto> {
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(DECODE_MAX_SIDE);
    limits.max_image_height = Some(DECODE_MAX_SIDE);
    limits.max_alloc = Some(DECODE_MAX_BYTES);
    reader.limits(limits);
    let decoded = reader.decode().ok()?;
    let small = if decoded.width() > PICTURE_MAX_SIDE || decoded.height() > PICTURE_MAX_SIDE {
        decoded.thumbnail(PICTURE_MAX_SIDE, PICTURE_MAX_SIDE)
    } else {
        decoded
    };
    let rgb = small.to_rgb8();
    let (width, height) = rgb.dimensions();
    let mut out = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 82)
        .encode_image(&rgb)
        .ok()?;
    Some(MessagePhoto {
        width,
        height,
        mini: None,
        sizes: vec![PhotoSize {
            width,
            height,
            file_id: None,
            path: None,
            bytes: Some(ImageBytes::new(out)),
        }],
        has_spoiler: false,
        is_secret: false,
        failed: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn card(title: &str) -> LinkPreview {
        LinkPreview {
            url: "https://example.com/".into(),
            title: title.into(),
            ..LinkPreview::default()
        }
    }

    #[test]
    fn with_no_fetcher_nothing_is_asked() {
        let ctx = egui::Context::default();
        assert!(lookup(&ctx, "https://example.com/").is_none());
    }

    #[test]
    fn a_card_is_fetched_one_time_and_then_comes_from_the_cache() {
        let ctx = egui::Context::default();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&calls);
        install_with(
            &ctx,
            Arc::new(move |url: &str| {
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                (url == "https://example.com/").then(|| card("Example"))
            }),
        );
        assert!(lookup(&ctx, "https://example.com/").is_none());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let found = loop {
            if let Some(found) = lookup(&ctx, "https://example.com/") {
                break found;
            }
            assert!(std::time::Instant::now() < deadline, "no card");
            std::thread::yield_now();
        };
        assert_eq!(found.title, "Example");
        for _ in 0..10 {
            assert!(lookup(&ctx, "https://example.com/").is_some());
        }
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        // A failed fetch is not asked again.
        assert!(lookup(&ctx, "https://example.com/none").is_none());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while calls.load(std::sync::atomic::Ordering::SeqCst) < 2 {
            assert!(std::time::Instant::now() < deadline, "no second fetch");
            std::thread::yield_now();
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
        for _ in 0..10 {
            assert!(lookup(&ctx, "https://example.com/none").is_none());
        }
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[test]
    fn an_address_that_is_not_web_is_never_fetched() {
        let ctx = egui::Context::default();
        install_with(
            &ctx,
            Arc::new(|_: &str| panic!("no fetch for this address")),
        );
        assert!(lookup(&ctx, "mailto:ada@example.com").is_none());
        assert!(lookup(&ctx, "file:///etc/passwd").is_none());
    }

    #[test]
    fn the_cache_drops_the_oldest_card() {
        let mut cache = Cache::new();
        for index in 0..=CACHE_CARDS {
            cache.put(&format!("https://example.com/{index}"), Entry::Failed);
        }
        assert_eq!(cache.entries.len(), CACHE_CARDS);
        assert!(!cache.entries.contains_key("https://example.com/0"));
        assert!(
            cache
                .entries
                .contains_key(&format!("https://example.com/{CACHE_CARDS}"))
        );
    }

    #[test]
    fn a_large_picture_becomes_a_small_jpeg() {
        let image = image::RgbImage::from_pixel(1600, 900, image::Rgb([200, 30, 30]));
        let mut png = Vec::new();
        image::DynamicImage::ImageRgb8(image)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .expect("png");
        let photo = small_jpeg(&png).expect("photo");
        assert_eq!((photo.width, photo.height), (PICTURE_MAX_SIDE, 405));
        let bytes = photo.sizes[0].bytes.as_ref().expect("bytes");
        assert_eq!(&bytes.as_slice()[..2], &[0xff, 0xd8]);
        assert!(small_jpeg(b"not an image").is_none());
    }
}
