//! The control endpoint in the window (ADR 0016): answer the requests of
//! the command line and the MCP server. A window request goes to
//! [`super::ui_control`] (ADR 0017).
//!
//! The listener thread of [`thinwire_core::control`] only queues a request
//! and wakes this thread. The answer of a read request comes from the core
//! view. A picture comes from the next frame of the window: egui gives the
//! pixels to a callback, and a thread of its own makes the PNG, so the UI
//! thread does not wait for the encoder.
//!
//! A window that the desktop does not show can get no frame: KDE on
//! Wayland gives none to a minimized window. `logic()` still runs then, so
//! a picture request that got no frame in [`FRAME_LIMIT`] ends with an
//! error that says what to do.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use base64::Engine as _;
use eframe::egui;
use thinwire_core::Core;
use thinwire_core::control::{self, Command, ErrorCode, Replier, Reply};

use super::startup;

/// How long a picture request or a window request waits for a frame of
/// the window.
pub(super) const FRAME_LIMIT: Duration = Duration::from_secs(3);

/// The text for a picture request that got no frame.
const NO_FRAME: &str =
    "The thinwire window gave no frame. Show the window on the screen, then try again.";

/// The replier of one picture request. The frame callback or the time
/// limit takes it, whichever comes first.
pub(super) type Slot = Arc<Mutex<Option<Replier>>>;

/// The picture requests that wait for a frame, each with its time limit.
static WAITING: Mutex<Vec<(Instant, Slot)>> = Mutex::new(Vec::new());

pub(super) fn take(slot: &Slot) -> Option<Replier> {
    slot.lock().unwrap_or_else(PoisonError::into_inner).take()
}

/// End each picture request that got no frame in time. The others stay.
fn expire(waiting: &mut Vec<(Instant, Slot)>, now: Instant) {
    waiting.retain(|(deadline, slot)| {
        if now < *deadline {
            // Keep it only while the frame callback did not answer.
            return slot
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .is_some();
        }
        if let Some(replier) = take(slot) {
            replier.send(Reply::error(ErrorCode::Timeout, NO_FRAME));
        }
        false
    });
}

/// Answer every request that waits. `closing`: the app shuts down, and the
/// window is hidden.
pub(crate) fn serve(core: &mut Core, ctx: &egui::Context, closing: bool) {
    expire(
        &mut WAITING.lock().unwrap_or_else(PoisonError::into_inner),
        Instant::now(),
    );
    for pending in startup::take_control() {
        if closing {
            pending
                .replier
                .send(Reply::error(ErrorCode::Closing, "thinwire is closing."));
            continue;
        }
        if let Command::Send {
            account,
            chat,
            text,
        } = &pending.command
        {
            // The core answers later, when the account took the message.
            core.control_send(account, chat, text, pending.replier);
            continue;
        }
        let view = core.view();
        if pending.command == Command::Screenshot && view.local_control() {
            screenshot(ctx, pending.replier);
        } else if pending.command.is_window() && view.local_control_ui() {
            let slot = wait_for_frame(pending.replier);
            super::ui_control::queue(ctx, pending.command, slot);
            ctx.request_repaint_after(FRAME_LIMIT);
        } else {
            pending
                .replier
                .send(control::answer(&view, &pending.command));
        }
    }
}

/// The slot of a request that waits for a frame. With no answer in
/// [`FRAME_LIMIT`], [`expire`] answers it.
fn wait_for_frame(replier: Replier) -> Slot {
    let slot: Slot = Arc::new(Mutex::new(Some(replier)));
    WAITING
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push((Instant::now() + FRAME_LIMIT, Arc::clone(&slot)));
    slot
}

/// Ask egui for the pixels of the next frame. With no frame in
/// [`FRAME_LIMIT`], [`expire`] answers the request.
fn screenshot(ctx: &egui::Context, replier: Replier) {
    let pixels_per_point = ctx.pixels_per_point();
    let slot = wait_for_frame(replier);
    let callback = egui::ScreenshotCallback::new(move |image: Arc<egui::ColorImage>| {
        let Some(replier) = take(&slot) else {
            return;
        };
        let spawned = std::thread::Builder::new()
            .name("thinwire-control-png".into())
            .spawn(move || replier.send(picture(&image, pixels_per_point)));
        if let Err(error) = spawned {
            tracing::warn!(%error, "the picture thread did not start");
        }
    });
    ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(callback));
    ctx.request_repaint();
    // `logic()` must run again at the limit, also with no other event.
    ctx.request_repaint_after(FRAME_LIMIT);
}

/// The reply with `image` as a PNG. The picture has no alpha channel: the
/// alpha of a frame buffer is not the look of the window.
fn picture(image: &egui::ColorImage, pixels_per_point: f32) -> Reply {
    let failed = || Reply::error(ErrorCode::Unsupported, "The picture could not be made.");
    let [width, height] = image.resolution();
    let (Ok(width), Ok(height)) = (u32::try_from(width), u32::try_from(height)) else {
        return failed();
    };
    let mut rgb = Vec::with_capacity(image.pixels().len() * 3);
    for pixel in image.pixels() {
        rgb.extend_from_slice(&[pixel.r(), pixel.g(), pixel.b()]);
    }
    let mut png = Vec::new();
    let encoded = image::ImageEncoder::write_image(
        image::codecs::png::PngEncoder::new(&mut png),
        &rgb,
        width,
        height,
        image::ExtendedColorType::Rgb8,
    );
    if encoded.is_err() {
        return failed();
    }
    Reply::Screenshot {
        width,
        height,
        pixels_per_point,
        png_base64: base64::engine::general_purpose::STANDARD.encode(&png),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_picture_is_a_png_of_the_same_size_with_no_alpha() {
        let mut image = egui::ColorImage::filled([3, 2], egui::Color32::from_rgb(10, 20, 30));
        image.pixels_mut()[5] = egui::Color32::from_rgba_premultiplied(200, 100, 50, 0);
        let Reply::Screenshot {
            width,
            height,
            pixels_per_point,
            png_base64,
        } = picture(&image, 2.0)
        else {
            panic!("not a picture");
        };
        assert_eq!((width, height), (3, 2));
        assert!((pixels_per_point - 2.0).abs() < f32::EPSILON);
        let png = base64::engine::general_purpose::STANDARD
            .decode(png_base64)
            .expect("base64");
        let decoded = image::load_from_memory(&png).expect("png");
        assert_eq!(decoded.color(), image::ColorType::Rgb8);
        let rgb = decoded.to_rgb8();
        assert_eq!(rgb.dimensions(), (3, 2));
        assert_eq!(rgb.get_pixel(0, 0).0, [10, 20, 30]);
        assert_eq!(rgb.get_pixel(2, 1).0, [200, 100, 50]);
    }

    #[test]
    fn a_picture_request_with_no_frame_ends_with_an_error_at_its_limit() {
        let start = Instant::now();
        let (late, late_reply) = Replier::channel();
        let (early, early_reply) = Replier::channel();
        let (done, _done_reply) = Replier::channel();
        let answered: Slot = Arc::new(Mutex::new(Some(done)));
        // The frame callback took this one.
        drop(take(&answered));
        let mut waiting = vec![
            (start + FRAME_LIMIT, Arc::new(Mutex::new(Some(late)))),
            (start + FRAME_LIMIT * 2, Arc::new(Mutex::new(Some(early)))),
            (start + FRAME_LIMIT * 2, answered),
        ];
        expire(&mut waiting, start + FRAME_LIMIT);
        assert_eq!(waiting.len(), 1, "only the request with time left stays");
        assert_eq!(
            late_reply.try_recv().ok(),
            Some(Reply::error(ErrorCode::Timeout, NO_FRAME))
        );
        assert!(
            early_reply.try_recv().is_err(),
            "it still waits for a frame"
        );
    }

    /// The frame serves the endpoint after the close step, so a request in
    /// a closing app gets "closing" and no picture of a hidden window.
    #[test]
    fn the_frame_serves_control_after_the_close_step() {
        let app = include_str!("mod.rs");
        let logic = &app[app.find("fn logic(").expect("logic")..];
        let logic = &logic[..logic.find("\n    }\n").expect("end")];
        let close = logic.find("self.handle_close(").expect("close");
        let serve = logic.find("control::serve(").expect("serve");
        assert!(close < serve);
        assert!(logic.contains("self.close_gate != CloseGate::Open"));
    }
}
