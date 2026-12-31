//! GIFs in their rows (`MessageVideo::is_gif`).
//!
//! A GIF whose file is here plays in the place of its thumbnail with no
//! click, with no sound, and again and again. It plays only while its row is
//! in view and the window has the focus. OS reduce-motion turns that off:
//! then a click plays it. A click on a GIF that plays pauses it. Each GIF in
//! view has a player of its own, beside the one clip of the open chat. The
//! file is a clip with no sound (GStreamer) or a real `.gif` file (module
//! `gif_file`).

use std::collections::HashMap;

use eframe::egui::{self, RichText};
use thinwire_core::Intent;
use thinwire_protocol::{MessagePhoto, MessageVideo};

use super::VideoKey;
use super::gif_file::{self, GifFile};
use super::player::{Frame, PlayState, VideoPlayer};
use crate::app::{icons, motion, photos, theme};

/// GIFs that play at one time. A window has no room for more, and each one
/// decodes on its own threads.
const MAX_PLAYERS: usize = 8;

/// The side of the play mark over a GIF that does not play.
const PLAY_SIDE: f32 = 48.0;

/// The player of one GIF, by the format of its file.
enum GifPlayer {
    Clip(VideoPlayer),
    File(GifFile),
}

impl GifPlayer {
    /// `None`: the file did not start to play.
    fn open(path: &std::path::Path, on_frame: impl Fn() + Send + Sync + 'static) -> Option<Self> {
        if gif_file::is_gif_file(path) {
            GifFile::open(path, on_frame).map(Self::File)
        } else {
            VideoPlayer::open_gif(path, on_frame).ok().map(Self::Clip)
        }
    }

    fn set_playing(&mut self, playing: bool) {
        match self {
            Self::Clip(player) => player.set_playing(playing),
            Self::File(player) => player.set_playing(playing),
        }
    }

    fn take_frame(&self) -> Option<Frame> {
        match self {
            Self::Clip(player) => player.take_frame(),
            Self::File(player) => player.take_frame(),
        }
    }

    fn poll(&mut self) -> PlayState {
        match self {
            Self::Clip(player) => player.poll(),
            Self::File(player) => player.state(),
        }
    }
}

/// One GIF of a thread on screen.
#[derive(Default)]
struct Gif {
    player: Option<GifPlayer>,
    /// The newest picture. It stays while the row is out of view.
    texture: Option<egui::TextureHandle>,
    /// What the user chose with a click. With no click, it plays by itself.
    choice: Option<bool>,
    /// The player refused the file.
    failed: bool,
    /// The last frame of the app that drew this row.
    drawn: u64,
}

#[derive(Default)]
pub(super) struct Gifs {
    clips: HashMap<VideoKey, Gif>,
    frame: u64,
}

impl Gifs {
    /// A frame of the app starts. A GIF that the frame before did not draw
    /// left the screen with its chat: its player stops.
    pub(super) fn begin_frame(&mut self) {
        let last = self.frame;
        self.clips.retain(|_, gif| gif.drawn == last);
        self.frame += 1;
    }

    pub(super) fn shutdown(&mut self) {
        self.clips.clear();
    }

    /// The window lost the focus: nothing plays until [`Self::show`] draws a
    /// row in a window with the focus.
    pub(super) fn pause_all(&mut self) {
        for player in self
            .clips
            .values_mut()
            .filter_map(|gif| gif.player.as_mut())
        {
            player.set_playing(false);
        }
    }

    /// The GIF of a row, with its thumbnail while it does not play.
    pub(super) fn show(
        &mut self,
        ui: &mut egui::Ui,
        key: &VideoKey,
        video: &MessageVideo,
        photo: Option<&MessagePhoto>,
        out: &mut Vec<Intent>,
    ) {
        let players = self
            .clips
            .values()
            .filter(|gif| gif.player.is_some())
            .count();
        let gif = self.clips.entry(key.clone()).or_default();
        gif.drawn = self.frame;
        // A click on the blurred picture shows it, as for a photo.
        if let Some(photo) = photo
            && photos::spoiler_hidden(ui.ctx(), &key.message_id, photo)
        {
            gif.player = None;
            photos::show(
                ui,
                key.protocol,
                &key.conversation_id,
                &key.message_id,
                photo,
                false,
                out,
            );
            return;
        }

        let rect = gif.picture(ui, key, video, photo, out);
        let failed = gif.failed || video.failed();
        let wanted = !failed && gif.choice.unwrap_or(motion::enabled(ui.ctx()));
        // A click asked for the file. A download that the app started shows
        // nothing: the row did not ask for it.
        let loading = wanted && gif.choice == Some(true) && video.file().is_none();
        let plays = wanted && video.file().is_some();
        let name = if plays { "Pause GIF" } else { "Play GIF" };
        let response = ui.interact(rect, ui.scope_id().with("gif"), egui::Sense::click());
        response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, name));
        if loading {
            let _ = ui.place(rect, |ui: &mut egui::Ui| {
                ui.centered_and_justified(motion::spinner).response
            });
        } else if !plays && !failed {
            let side = PLAY_SIDE.min(rect.height() * 0.6).min(rect.width() * 0.6);
            icons::play_badge(ui.painter(), rect.center(), side);
        }
        let mut play = response.clicked() && !plays && !loading;
        if response.clicked() && plays {
            gif.choice = Some(false);
        }
        if failed {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("Couldn't play this GIF.")
                        .small()
                        .color(theme::palette(ui).error),
                );
                play |= super::small_button(ui, "Retry");
            });
        }
        if play {
            gif.choice = Some(true);
            gif.failed = false;
            if video.file().is_none() {
                out.push(Intent::PlayVideo {
                    protocol: key.protocol,
                    conversation_id: key.conversation_id.clone(),
                    message_id: key.message_id.clone(),
                    file_id: video.file_id(),
                });
            }
        }
        if response.clicked() || play {
            ui.ctx().request_repaint();
        }
        gif.run(
            ui.ctx(),
            video,
            plays && gif.choice != Some(false),
            ui.is_rect_visible(rect),
            players < MAX_PLAYERS,
        );
    }
}

impl Gif {
    /// The newest picture of the GIF, else its thumbnail, else an empty box
    /// of its size: the row does not move when the GIF starts.
    fn picture(
        &self,
        ui: &mut egui::Ui,
        key: &VideoKey,
        video: &MessageVideo,
        photo: Option<&MessagePhoto>,
        out: &mut Vec<Intent>,
    ) -> egui::Rect {
        // A thumbnail that did not load has its own Retry button. The GIF
        // does not need the thumbnail, so an empty box takes its place.
        let photo = photo.filter(|photo| !photo.failed);
        if self.texture.is_none()
            && let Some(photo) = photo
        {
            return ui
                .scope(|ui| {
                    photos::show(
                        ui,
                        key.protocol,
                        &key.conversation_id,
                        &key.message_id,
                        photo,
                        false,
                        out,
                    )
                })
                .response
                .rect;
        }
        let (width, height) = match (video.size(), photo, &self.texture) {
            ((width, height), _, _) if width > 0 && height > 0 => (width, height),
            (_, Some(photo), _) => (photo.width, photo.height),
            (_, None, Some(texture)) => {
                let [width, height] = texture.resolution();
                (width as u32, height as u32)
            }
            (_, None, None) => UNKNOWN_SIZE,
        };
        let size = photos::fit_width(photos::photo_box(width, height), ui.available_width());
        let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
        match &self.texture {
            Some(texture) => egui::Image::from_texture(texture)
                .corner_radius(theme::radius::ROW)
                .paint_at(ui, rect),
            None => {
                ui.painter().rect_filled(
                    rect,
                    theme::radius::ROW,
                    egui::Color32::from_black_alpha(24),
                );
            }
        }
        rect
    }

    /// Start, pause, or stop the player for this frame, and take its newest
    /// picture.
    fn run(
        &mut self,
        ctx: &egui::Context,
        video: &MessageVideo,
        plays: bool,
        in_view: bool,
        room: bool,
    ) {
        if !in_view {
            self.player = None;
            return;
        }
        let plays = plays && ctx.input(has_focus);
        if plays
            && self.player.is_none()
            && room
            && let Some(path) = video.file()
        {
            let repaint = ctx.clone();
            self.player = GifPlayer::open(path.as_path(), move || repaint.request_repaint());
            if self.player.is_none() {
                tracing::warn!("a GIF could not start");
                self.failed = true;
            }
        }
        let Some(player) = self.player.as_mut() else {
            return;
        };
        player.set_playing(plays);
        if let Some(frame) = player.take_frame() {
            super::show_frame(ctx, &mut self.texture, &frame);
        }
        match player.poll() {
            PlayState::Playing => ctx.request_repaint_after(super::POLL),
            PlayState::Failed => {
                self.failed = true;
                self.player = None;
                ctx.request_repaint();
            }
            PlayState::Paused | PlayState::Ended => {}
        }
    }
}

/// The box of a GIF when nobody says its size.
const UNKNOWN_SIZE: (u32, u32) = (320, 180);

/// The window has the focus. A platform that does not say counts as yes.
fn has_focus(input: &egui::InputState) -> bool {
    input.viewport().focused.unwrap_or(input.focused)
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    use thinwire_protocol::{AudioPath, ProtocolId};

    use super::*;

    fn key() -> VideoKey {
        VideoKey {
            protocol: ProtocolId::Telegram,
            conversation_id: "telegram:1".into(),
            message_id: "telegram:1:5".into(),
        }
    }

    struct Clip(PathBuf);

    impl Clip {
        fn new(name: &str, bytes: &[u8]) -> Self {
            let dir = std::env::temp_dir()
                .join("thinwire-video-tests")
                .join(format!("{}-{name}", std::process::id()));
            std::fs::create_dir_all(&dir).expect("dir");
            std::fs::write(dir.join("clip.mp4"), bytes).expect("write");
            Self(dir)
        }

        fn path(&self) -> PathBuf {
            self.0.join("clip.mp4")
        }
    }

    impl Drop for Clip {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn gif(path: Option<&Path>) -> MessageVideo {
        let path = path.and_then(|path| AudioPath::new(path.to_string_lossy().into_owned()));
        MessageVideo::new(0, 64, 36, 31, path)
            .expect("clip")
            .into_gif()
    }

    /// One frame of the app: the row, with the events of `events`.
    fn frame(
        ctx: &egui::Context,
        gifs: &mut Gifs,
        video: &MessageVideo,
        focused: bool,
        events: Vec<egui::Event>,
    ) -> Vec<Intent> {
        let mut out = Vec::new();
        gifs.begin_frame();
        let input = egui::RawInput {
            focused,
            events,
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(400.0, 300.0),
            )),
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                gifs.show(ui, &key(), video, None, &mut out);
            });
        });
        output.textures_delta.clear();
        out
    }

    fn click(ctx: &egui::Context, gifs: &mut Gifs, video: &MessageVideo) -> Vec<Intent> {
        let pos = egui::pos2(30.0, 30.0);
        let button = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        let mut out = frame(ctx, gifs, video, true, vec![egui::Event::PointerMoved(pos)]);
        out.extend(frame(ctx, gifs, video, true, vec![button(true)]));
        out.extend(frame(ctx, gifs, video, true, vec![button(false)]));
        out
    }

    fn playing(gifs: &mut Gifs) -> bool {
        gifs.clips
            .get_mut(&key())
            .and_then(|gif| gif.player.as_mut())
            .is_some_and(|player| player.poll() == PlayState::Playing)
    }

    /// A GIF with a file plays with no click, and its picture shows. A
    /// window with no focus pauses it. A click pauses it until the next one.
    /// A row that leaves the screen has no player.
    #[test]
    fn a_gif_plays_by_itself_and_a_click_pauses_it() {
        let clip = Clip::new("gif-row", include_bytes!("fixtures/clip.mp4"));
        let video = gif(Some(&clip.path()));
        let ctx = egui::Context::default();
        let mut gifs = Gifs::default();
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline && gifs.clips.values().all(|gif| gif.texture.is_none()) {
            assert!(frame(&ctx, &mut gifs, &video, true, Vec::new()).is_empty());
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(gifs.clips[&key()].texture.is_some(), "a picture came");
        assert!(playing(&mut gifs));

        frame(&ctx, &mut gifs, &video, false, Vec::new());
        assert!(!playing(&mut gifs), "no focus");
        frame(&ctx, &mut gifs, &video, true, Vec::new());
        assert!(playing(&mut gifs));
        gifs.pause_all();
        assert!(!playing(&mut gifs), "the window lost the focus");

        assert!(click(&ctx, &mut gifs, &video).is_empty());
        frame(&ctx, &mut gifs, &video, true, Vec::new());
        assert!(!playing(&mut gifs), "the user paused it");
        click(&ctx, &mut gifs, &video);
        frame(&ctx, &mut gifs, &video, true, Vec::new());
        assert!(playing(&mut gifs), "the next click plays it");

        gifs.begin_frame();
        assert!(!gifs.clips.is_empty(), "the last frame drew it");
        gifs.begin_frame();
        assert!(gifs.clips.is_empty(), "its chat is gone");
    }

    /// A real `.gif` file plays in its row as a clip does.
    #[test]
    fn a_gif_file_plays_in_its_row() {
        let bytes = super::super::gif_file::tests::gif_bytes(&[[255, 0, 0], [0, 0, 255]]);
        let clip = Clip::new("gif-image", &bytes);
        let video = gif(Some(&clip.path()));
        let ctx = egui::Context::default();
        let mut gifs = Gifs::default();
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline && gifs.clips.values().all(|gif| gif.texture.is_none()) {
            frame(&ctx, &mut gifs, &video, true, Vec::new());
            std::thread::sleep(Duration::from_millis(20));
        }
        let shown = gifs.clips[&key()].texture.as_ref().expect("a picture");
        assert_eq!(shown.resolution(), [8, 4]);
        assert!(playing(&mut gifs));
        click(&ctx, &mut gifs, &video);
        frame(&ctx, &mut gifs, &video, true, Vec::new());
        assert!(!playing(&mut gifs));
    }

    /// With OS reduce-motion, a GIF waits for a click.
    #[test]
    fn reduce_motion_waits_for_a_click() {
        let clip = Clip::new("gif-still", include_bytes!("fixtures/clip.mp4"));
        let video = gif(Some(&clip.path()));
        let ctx = egui::Context::default();
        motion::apply(&ctx, true);
        let mut gifs = Gifs::default();
        frame(&ctx, &mut gifs, &video, true, Vec::new());
        assert!(gifs.clips[&key()].player.is_none());
        click(&ctx, &mut gifs, &video);
        frame(&ctx, &mut gifs, &video, true, Vec::new());
        assert!(playing(&mut gifs));
    }

    /// With no file, a click asks for the download one time. The file then
    /// plays. A file that is not a video shows the failure one time, and it
    /// does not start again by itself.
    #[test]
    fn a_click_asks_for_the_file_and_a_bad_file_fails() {
        let ctx = egui::Context::default();
        let mut gifs = Gifs::default();
        let remote = gif(None);
        assert!(frame(&ctx, &mut gifs, &remote, true, Vec::new()).is_empty());
        let asked = Intent::PlayVideo {
            protocol: ProtocolId::Telegram,
            conversation_id: "telegram:1".into(),
            message_id: "telegram:1:5".into(),
            file_id: 31,
        };
        assert_eq!(click(&ctx, &mut gifs, &remote), vec![asked]);
        assert!(
            click(&ctx, &mut gifs, &remote).is_empty(),
            "the download runs"
        );

        let bad = Clip::new("gif-bad", b"not a video");
        let video = gif(Some(&bad.path()));
        // Longer than the start limit of the player.
        let deadline = Instant::now() + Duration::from_secs(24);
        while Instant::now() < deadline && !gifs.clips[&key()].failed {
            frame(&ctx, &mut gifs, &video, true, Vec::new());
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(gifs.clips[&key()].failed);
        frame(&ctx, &mut gifs, &video, true, Vec::new());
        assert!(gifs.clips[&key()].player.is_none());
    }
}
