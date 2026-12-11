//! The preview card of a web link, under the text of a bubble: the picture
//! of the page (with a play mark for a video), the title, the description,
//! and the host of the address. A click opens the address through the same
//! opener as a link in the text. The card shows the host of the address
//! that a click opens, not the site name that the page gives, so a page
//! cannot name another site.

use eframe::egui::{self, Color32, RichText};
use thinwire_core::Intent;
use thinwire_protocol::{LinkPreview, MessagePhoto, ProtocolId};

use super::{icons, photos, theme};

/// The widest card, in points. A narrow bubble makes it narrower.
pub(crate) const CARD_MAX_WIDTH: f32 = 360.0;
/// The tallest picture of a card.
const IMAGE_MAX_HEIGHT: f32 = 320.0;
/// The lowest picture of a card.
const IMAGE_MIN_HEIGHT: f32 = 96.0;
/// A picture less wide than this, in pixels, shows small at the side of the
/// text: a stretched thumbnail looks blurred.
const SMALL_PICTURE: u32 = 240;
/// The side of a small picture.
const THUMB_SIDE: f32 = 64.0;
/// The space inside the card around the text.
const PAD: f32 = 8.0;
/// The side of the play mark over the picture of a video.
const PLAY_SIDE: f32 = 48.0;
/// Rows of the title and of the description.
const TITLE_ROWS: usize = 2;
const TEXT_ROWS: usize = 2;

/// The message that has the card.
pub(crate) struct Owner<'a> {
    pub protocol: ProtocolId,
    pub conversation_id: &'a str,
    pub message_id: &'a str,
    pub outbound: bool,
    /// The thread is in selection mode: a click selects the bubble.
    pub selecting: bool,
}

/// The address that a click on the card opens, and its host. Only an
/// `http` or `https` address has a card.
pub(crate) fn target(preview: &LinkPreview) -> Option<(String, String)> {
    let url = thinwire_protocol::openable_url(&preview.url)?;
    let parsed = url::Url::parse(&url).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    let host = parsed.host_str()?.to_ascii_lowercase();
    let host = host.strip_prefix("www.").unwrap_or(&host).to_owned();
    Some((url, host))
}

/// The web link whose card the app makes itself: the first `http` or
/// `https` link of a text message that has no card and no media. Telegram
/// makes a card for each link that it can, and its sender can turn the card
/// off, so the app makes none for Telegram.
pub(crate) fn fetch_link(message: &thinwire_protocol::ChatMessage) -> Option<&str> {
    if message.link_preview.is_some()
        || message.photo.is_some()
        || message.video.is_some()
        || message.audio.is_some()
        || message.file.is_some()
        || message.protocol.kind() == thinwire_protocol::ProtocolKind::Telegram
    {
        return None;
    }
    message
        .links
        .iter()
        .filter_map(|link| link.url())
        .find(|url| {
            url::Url::parse(url).is_ok_and(|parsed| matches!(parsed.scheme(), "http" | "https"))
        })
}

/// The name of the card for a screen reader: "Link preview, {title}, {host}".
pub(crate) fn access_name(preview: &LinkPreview, host: &str) -> String {
    let title = preview.title.trim();
    if title.is_empty() {
        format!("Link preview, {host}")
    } else {
        format!("Link preview, {title}, {host}")
    }
}

/// Draws the card at the full width that the bubble gives, up to
/// [`CARD_MAX_WIDTH`]. Nothing shows for a card with no `http` or `https`
/// address.
pub(crate) fn show(
    ui: &mut egui::Ui,
    preview: &LinkPreview,
    owner: &Owner<'_>,
    out: &mut Vec<Intent>,
) {
    let Some((url, host)) = target(preview) else {
        return;
    };
    let palette = theme::palette(ui);
    let dark = ui.visuals().dark_mode;
    let (title_ink, text_ink) = if owner.outbound {
        (palette.on_out, palette.out_meta)
    } else {
        (palette.text, palette.text2)
    };
    let width = ui.available_width().clamp(THUMB_SIDE * 2.0, CARD_MAX_WIDTH);
    let under = ui.painter().add(egui::Shape::Noop);
    ui.add_space(super::theme::space::XS);
    let top = ui.cursor().min;
    let large = preview
        .photo
        .as_ref()
        .filter(|photo| photo.width == 0 || photo.width >= SMALL_PICTURE);
    let small = preview
        .photo
        .as_ref()
        .filter(|photo| photo.width > 0 && photo.width < SMALL_PICTURE);
    let inner = ui
        .allocate_ui_with_layout(
            egui::vec2(width, 0.0),
            egui::Layout::top_down(egui::Align::Min),
            |ui| {
                ui.set_width(width);
                ui.spacing_mut().item_spacing.y = 2.0;
                if let Some(photo) = large {
                    picture(ui, photo, preview.is_video, width, owner, out);
                    ui.add_space(PAD - 2.0);
                } else {
                    ui.add_space(PAD);
                }
                ui.horizontal_top(|ui| {
                    ui.add_space(PAD);
                    if let Some(photo) = small {
                        let (rect, _) = ui.allocate_exact_size(
                            egui::vec2(THUMB_SIDE, THUMB_SIDE),
                            egui::Sense::hover(),
                        );
                        paint_picture(ui, rect, photo, preview.is_video, owner, out);
                    }
                    let text_width = (ui.available_width() - PAD).max(32.0);
                    ui.vertical(|ui| {
                        ui.set_width(text_width);
                        ui.spacing_mut().item_spacing.y = 2.0;
                        words(ui, preview, &host, text_width, title_ink, text_ink);
                    });
                });
                ui.add_space(PAD);
            },
        )
        .response;
    let rect = egui::Rect::from_min_max(top, egui::pos2(top.x + width, inner.rect.max.y));
    ui.painter().set(
        under,
        egui::Shape::rect_filled(
            rect,
            egui::CornerRadius::same(6),
            theme::quote_fill(dark, owner.outbound),
        ),
    );
    let response = ui
        .interact(
            rect,
            egui::Id::unique(("link-card", owner.message_id)),
            egui::Sense::click(),
        )
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    let name = access_name(preview, &host);
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Link, true, &name));
    if response.clicked() && !owner.selecting {
        super::links::open_url(&url);
    }
}

/// The picture over the full width of the card.
fn picture(
    ui: &mut egui::Ui,
    photo: &MessagePhoto,
    is_video: bool,
    width: f32,
    owner: &Owner<'_>,
    out: &mut Vec<Intent>,
) {
    let height = picture_height(photo, width);
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::hover());
    paint_picture(ui, rect, photo, is_video, owner, out);
}

/// The height of the full-width picture: the shape of the picture, from
/// [`IMAGE_MIN_HEIGHT`] to [`IMAGE_MAX_HEIGHT`]. A picture of unknown size
/// is 16:9.
pub(crate) fn picture_height(photo: &MessagePhoto, width: f32) -> f32 {
    let ratio = if photo.width > 0 && photo.height > 0 {
        photo.height as f32 / photo.width as f32
    } else {
        9.0 / 16.0
    };
    (width * ratio).clamp(IMAGE_MIN_HEIGHT, IMAGE_MAX_HEIGHT)
}

fn paint_picture(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    photo: &MessagePhoto,
    is_video: bool,
    owner: &Owner<'_>,
    out: &mut Vec<Intent>,
) {
    photos::cover(
        ui,
        rect,
        owner.protocol,
        owner.conversation_id,
        owner.message_id,
        photo,
        out,
    );
    if is_video {
        let side = PLAY_SIDE.min(rect.height() * 0.6).min(rect.width() * 0.6);
        icons::play_badge(ui.painter(), rect.center(), side);
    }
}

/// The title, the description, and the site line.
fn words(
    ui: &mut egui::Ui,
    preview: &LinkPreview,
    host: &str,
    width: f32,
    title_ink: Color32,
    text_ink: Color32,
) {
    let title = preview.title.trim();
    if !title.is_empty() {
        let font = egui::FontId::new(
            egui::TextStyle::Body.resolve(ui.style()).size,
            theme::semibold(),
        );
        rows(ui, title, font, title_ink, width, TITLE_ROWS);
    }
    let description = preview.description.trim();
    if !description.is_empty() {
        let font = egui::TextStyle::Small.resolve(ui.style());
        rows(ui, description, font, text_ink, width, TEXT_ROWS);
    }
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        let side = ui.text_style_height(&egui::TextStyle::Small);
        let (rect, _) = ui.allocate_exact_size(egui::vec2(side, side), egui::Sense::hover());
        icons::link(ui.painter(), rect.center(), side, text_ink);
        let label = ui.add(
            egui::Label::new(RichText::new(host).small().color(text_ink))
                .selectable(false)
                .truncate(),
        );
        hide(ui, label.id);
    });
}

/// `text` in at most `max_rows` rows of `width`, cut with "…".
fn rows(
    ui: &mut egui::Ui,
    text: &str,
    font: egui::FontId,
    color: Color32,
    width: f32,
    max_rows: usize,
) {
    let mut job = egui::text::LayoutJob::single_section(
        text.to_owned(),
        egui::TextFormat::simple(font, color),
    );
    job.wrap = egui::text::TextWrapping {
        max_width: width,
        max_rows,
        break_anywhere: false,
        overflow_character: Some('…'),
    };
    let galley = ui.ctx().fonts_mut(|fonts| fonts.layout_job(job));
    let label = ui.add(egui::Label::new(galley).selectable(false));
    hide(ui, label.id);
}

/// The card has one name for a screen reader: its parts have none.
fn hide(ui: &egui::Ui, id: egui::Id) {
    ui.ctx().accesskit_node_builder(id, |node| {
        node.set_hidden();
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn preview(url: &str) -> LinkPreview {
        LinkPreview {
            url: url.into(),
            title: "Reel by Los Chistes".into(),
            ..LinkPreview::default()
        }
    }

    #[test]
    fn the_card_names_the_host_that_a_click_opens() {
        let (url, host) =
            target(&preview("https://www.facebook.com/share/r/1FQTZzns4k/")).expect("target");
        assert_eq!(url, "https://www.facebook.com/share/r/1FQTZzns4k/");
        assert_eq!(host, "facebook.com");
        let mut spoof = preview("https://evil.example/x");
        spoof.site_name = "facebook.com".into();
        assert_eq!(target(&spoof).expect("target").1, "evil.example");
    }

    #[test]
    fn only_a_web_address_has_a_card() {
        assert!(target(&preview("mailto:ada@example.com")).is_none());
        assert!(target(&preview("javascript:alert(1)")).is_none());
        assert!(target(&preview("")).is_none());
    }

    #[test]
    fn the_access_name_has_the_title_and_the_host() {
        let card = preview("https://youtu.be/abc");
        assert_eq!(
            access_name(&card, "youtu.be"),
            "Link preview, Reel by Los Chistes, youtu.be"
        );
        assert_eq!(
            access_name(&LinkPreview::default(), "example.com"),
            "Link preview, example.com"
        );
    }

    #[test]
    fn the_picture_keeps_its_shape_inside_the_limits() {
        let photo = |width, height| MessagePhoto {
            width,
            height,
            mini: None,
            sizes: Vec::new(),
            has_spoiler: false,
            is_secret: false,
            failed: false,
        };
        assert!((picture_height(&photo(1280, 720), 320.0) - 180.0).abs() < 0.01);
        assert!((picture_height(&photo(720, 1280), 320.0) - IMAGE_MAX_HEIGHT).abs() < 0.01);
        assert!((picture_height(&photo(2000, 100), 320.0) - IMAGE_MIN_HEIGHT).abs() < 0.01);
        assert!((picture_height(&photo(0, 0), 320.0) - 180.0).abs() < 0.01);
    }
}
