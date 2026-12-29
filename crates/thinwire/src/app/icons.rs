//! Icons the shell draws itself. Inter and the egui fallback fonts miss several
//! symbol glyphs, so each mark is painted here. Every icon fits a square of
//! `size` centered on `center`. Stroke icons and filled protocol marks share
//! this module.
//!
//! Protocol marks are original drawings that only resemble the common shapes.
//! They are not the brand assets.

use eframe::egui::{self, Color32, Pos2, Shape, Stroke, Vec2};
use thinwire_protocol::{ProtocolId, ProtocolKind};

use super::motion::mix;

fn at(center: Pos2, unit: f32, x: f32, y: f32) -> Pos2 {
    center + Vec2::new(x, y) * unit
}

/// A plus: add an account.
pub(crate) fn plus(painter: &egui::Painter, center: Pos2, size: f32, color: Color32) {
    let stroke = Stroke::new(1.75, color);
    let half = size * 0.32;
    painter.line_segment(
        [center - Vec2::new(half, 0.0), center + Vec2::new(half, 0.0)],
        stroke,
    );
    painter.line_segment(
        [center - Vec2::new(0.0, half), center + Vec2::new(0.0, half)],
        stroke,
    );
}

/// A cross: cancel a reply or an edit.
pub(crate) fn cross(painter: &egui::Painter, center: Pos2, size: f32, color: Color32) {
    let stroke = Stroke::new(1.75, color);
    let half = size * 0.26;
    painter.line_segment(
        [
            center - Vec2::new(half, half),
            center + Vec2::new(half, half),
        ],
        stroke,
    );
    painter.line_segment(
        [
            center + Vec2::new(-half, half),
            center + Vec2::new(half, -half),
        ],
        stroke,
    );
}

/// A gear drawn as a ring with eight teeth: settings.
pub(crate) fn gear(painter: &egui::Painter, center: Pos2, size: f32, color: Color32) {
    let stroke = Stroke::new(1.5, color);
    let unit = size / 16.0;
    painter.circle_stroke(center, 3.2 * unit, stroke);
    for step in 0..8 {
        let angle = step as f32 * std::f32::consts::FRAC_PI_4;
        let dir = Vec2::angled(angle);
        painter.line_segment(
            [center + dir * 5.6 * unit, center + dir * 7.4 * unit],
            stroke,
        );
    }
    painter.circle_stroke(center, 5.6 * unit, stroke);
}

/// A magnifying glass: search.
pub(crate) fn search(painter: &egui::Painter, center: Pos2, size: f32, color: Color32) {
    let stroke = Stroke::new(1.5, color);
    let unit = size / 14.0;
    let lens = at(center, unit, -1.5, -1.5);
    painter.circle_stroke(lens, 4.6 * unit, stroke);
    painter.line_segment([at(lens, unit, 3.4, 3.4), at(lens, unit, 6.6, 6.6)], stroke);
}

/// An arrow that points up: send.
pub(crate) fn arrow_up(painter: &egui::Painter, center: Pos2, size: f32, color: Color32) {
    let stroke = Stroke::new(2.0, color);
    let unit = size / 16.0;
    painter.line_segment(
        [at(center, unit, 0.0, 6.0), at(center, unit, 0.0, -6.0)],
        stroke,
    );
    painter.line_segment(
        [at(center, unit, -5.5, -0.5), at(center, unit, 0.0, -6.0)],
        stroke,
    );
    painter.line_segment(
        [at(center, unit, 5.5, -0.5), at(center, unit, 0.0, -6.0)],
        stroke,
    );
}

/// A chevron that points left: back to the list above.
pub(crate) fn chevron_left(painter: &egui::Painter, center: Pos2, size: f32, color: Color32) {
    let stroke = Stroke::new(2.0, color);
    let unit = size / 16.0;
    painter.line_segment(
        [at(center, unit, 2.5, -6.0), at(center, unit, -3.5, 0.0)],
        stroke,
    );
    painter.line_segment(
        [at(center, unit, -3.5, 0.0), at(center, unit, 2.5, 6.0)],
        stroke,
    );
}

/// A chevron that points right: open the column on the left again.
pub(crate) fn chevron_right(painter: &egui::Painter, center: Pos2, size: f32, color: Color32) {
    let stroke = Stroke::new(2.0, color);
    let unit = size / 16.0;
    painter.line_segment(
        [at(center, unit, -2.5, -6.0), at(center, unit, 3.5, 0.0)],
        stroke,
    );
    painter.line_segment(
        [at(center, unit, 3.5, 0.0), at(center, unit, -2.5, 6.0)],
        stroke,
    );
}

/// A hash sign: one topic of a forum.
pub(crate) fn hash(painter: &egui::Painter, center: Pos2, size: f32, color: Color32) {
    let stroke = Stroke::new(1.6, color);
    let unit = size / 16.0;
    for x in [-2.0, 2.5] {
        painter.line_segment(
            [
                at(center, unit, x + 1.0, -6.0),
                at(center, unit, x - 1.0, 6.0),
            ],
            stroke,
        );
    }
    for y in [-2.5, 2.5] {
        painter.line_segment(
            [at(center, unit, -6.0, y), at(center, unit, 6.0, y)],
            stroke,
        );
    }
}

/// Three rows of a list, each with its dot: the chats of every account.
pub(crate) fn all_chats(painter: &egui::Painter, center: Pos2, size: f32, color: Color32) {
    let stroke = Stroke::new(1.75, color);
    let unit = size / 16.0;
    for y in [-4.5, 0.0, 4.5] {
        painter.circle_filled(at(center, unit, -5.0, y), 1.1 * unit.max(1.0), color);
        painter.line_segment(
            [at(center, unit, -1.5, y), at(center, unit, 6.0, y)],
            stroke,
        );
    }
}

/// Two links of a chain: the site line of a link card.
pub(crate) fn link(painter: &egui::Painter, center: Pos2, size: f32, color: Color32) {
    let stroke = Stroke::new(1.5, color);
    let unit = size / 16.0;
    // Each link is a short capsule on the diagonal.
    for (x, y) in [(-2.4, 2.4), (2.4, -2.4)] {
        let middle = at(center, unit, x, y);
        let half = Vec2::new(2.2, -2.2) * unit;
        painter.add(Shape::closed_line(
            capsule(middle - half, middle + half, 2.6 * unit),
            stroke,
        ));
    }
}

/// The outline of a capsule from `a` to `b` with round ends of `radius`.
fn capsule(a: Pos2, b: Pos2, radius: f32) -> Vec<Pos2> {
    const STEPS: usize = 8;
    let along = (b - a).angle();
    let mut points = Vec::with_capacity(2 * (STEPS + 1));
    for (end, start) in [
        (b, along - std::f32::consts::FRAC_PI_2),
        (a, along + std::f32::consts::FRAC_PI_2),
    ] {
        for step in 0..=STEPS {
            let angle = start + std::f32::consts::PI * step as f32 / STEPS as f32;
            points.push(end + Vec2::angled(angle) * radius);
        }
    }
    points
}

/// A round play mark over a picture: the card of a video link.
pub(crate) fn play_badge(painter: &egui::Painter, center: Pos2, size: f32) {
    let radius = size / 2.0;
    painter.circle_filled(center, radius, Color32::from_black_alpha(150));
    painter.circle_stroke(
        center,
        radius,
        Stroke::new(1.5, Color32::from_white_alpha(220)),
    );
    let unit = size / 16.0;
    painter.add(Shape::convex_polygon(
        vec![
            at(center, unit, -2.2, -3.6),
            at(center, unit, 4.0, 0.0),
            at(center, unit, -2.2, 3.6),
        ],
        Color32::WHITE,
        Stroke::NONE,
    ));
}

/// A small button with a painted play mark before its label. The label is
/// also its name for a screen reader. `true` on a click.
pub(crate) fn play_button(ui: &mut egui::Ui, label: &str) -> bool {
    let mark = egui::IdSalt::new("play-mark");
    let shown = egui::Button::new((
        egui::Atom::custom(mark, egui::vec2(10.0, 12.0)),
        egui::RichText::new(label).small(),
    ))
    .atom_ui(ui);
    if let Some(rect) = shown.rect(mark) {
        let ink = ui.style().interact(&shown.response).text_color();
        play_mark(ui.painter(), rect.center(), 16.0, ink);
    }
    let enabled = ui.is_enabled();
    shown
        .response
        .widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, label));
    shown.response.clicked()
}

/// A play triangle.
fn play_mark(painter: &egui::Painter, center: Pos2, size: f32, color: Color32) {
    let unit = size / 16.0;
    painter.add(Shape::convex_polygon(
        vec![
            at(center, unit, -2.6, -4.4),
            at(center, unit, 4.8, 0.0),
            at(center, unit, -2.6, 4.4),
        ],
        color,
        Stroke::NONE,
    ));
}

/// A speech bubble with two text lines: the empty chat state.
pub(crate) fn chat_bubble(painter: &egui::Painter, center: Pos2, size: f32, color: Color32) {
    let stroke = Stroke::new(2.0, color);
    let unit = size / 48.0;
    let body =
        egui::Rect::from_center_size(at(center, unit, 0.0, -2.0), Vec2::new(40.0, 30.0) * unit);
    painter.rect_stroke(
        body,
        egui::CornerRadius::same((10.0 * unit).round().clamp(2.0, 255.0) as u8),
        stroke,
        egui::StrokeKind::Inside,
    );
    painter.add(egui::Shape::line(
        vec![
            at(center, unit, -8.0, 13.0),
            at(center, unit, -12.0, 21.0),
            at(center, unit, -3.0, 13.0),
        ],
        stroke,
    ));
    for (y, half) in [(-8.0, 10.0), (0.0, 6.0)] {
        painter.line_segment(
            [at(center, unit, -half, y), at(center, unit, half, y)],
            stroke,
        );
    }
}

fn bell_body(painter: &egui::Painter, center: Pos2, unit: f32, stroke: Stroke) {
    painter.add(egui::Shape::line(
        vec![
            at(center, unit, -5.0, 4.0),
            at(center, unit, -4.0, 3.0),
            at(center, unit, -4.0, -1.5),
            at(center, unit, -2.5, -4.5),
            at(center, unit, 0.0, -5.5),
            at(center, unit, 2.5, -4.5),
            at(center, unit, 4.0, -1.5),
            at(center, unit, 4.0, 3.0),
            at(center, unit, 5.0, 4.0),
            at(center, unit, -5.0, 4.0),
        ],
        stroke,
    ));
    painter.line_segment(
        [at(center, unit, -1.6, 6.8), at(center, unit, 1.6, 6.8)],
        stroke,
    );
}

/// A bell: the chat makes noise.
pub(crate) fn bell(painter: &egui::Painter, center: Pos2, size: f32, color: Color32) {
    bell_body(painter, center, size / 16.0, Stroke::new(1.5, color));
}

/// A bell with a slash: the chat is muted.
pub(crate) fn bell_off(painter: &egui::Painter, center: Pos2, size: f32, color: Color32) {
    let stroke = Stroke::new(1.5, color);
    let unit = size / 16.0;
    bell_body(painter, center, unit, stroke);
    painter.line_segment(
        [at(center, unit, -6.5, -6.5), at(center, unit, 6.5, 6.5)],
        stroke,
    );
}

/// The outline of a telephone handset, turned by `turn` (cosine and sine).
fn handset(center: Pos2, unit: f32, turn: Vec2) -> Vec<Pos2> {
    const OUTLINE: [(f32, f32); 15] = [
        (-6.0, -4.8),
        (-4.8, -6.0),
        (-2.8, -6.0),
        (-1.7, -3.0),
        (-3.0, -1.7),
        (-1.3, 1.3),
        (1.7, 3.0),
        (3.0, 1.7),
        (6.0, 2.8),
        (6.0, 4.8),
        (4.8, 6.0),
        (1.5, 5.4),
        (-2.3, 2.3),
        (-5.0, -1.2),
        (-6.0, -4.8),
    ];
    OUTLINE
        .iter()
        .map(|&(x, y)| {
            at(
                center,
                unit,
                x * turn.x - y * turn.y,
                x * turn.y + y * turn.x,
            )
        })
        .collect()
}

/// A telephone handset: a voice call.
pub(crate) fn phone(painter: &egui::Painter, center: Pos2, size: f32, color: Color32) {
    painter.add(Shape::line(
        handset(center, size / 16.0, Vec2::new(1.0, 0.0)),
        Stroke::new(1.5, color),
    ));
}

/// A handset that lies down: end the call.
pub(crate) fn hang_up(painter: &egui::Painter, center: Pos2, size: f32, color: Color32) {
    let turn = Vec2::angled(135.0_f32.to_radians());
    // The handset is in the upper half after the turn.
    let center = center + Vec2::new(0.0, size * 0.1);
    painter.add(Shape::line(
        handset(center, size / 16.0, turn),
        Stroke::new(1.75, color),
    ));
}

fn camera_body(painter: &egui::Painter, center: Pos2, unit: f32, stroke: Stroke) {
    painter.rect_stroke(
        egui::Rect::from_min_max(at(center, unit, -7.0, -4.5), at(center, unit, 2.5, 4.5)),
        2.0 * unit,
        stroke,
        egui::StrokeKind::Middle,
    );
    painter.add(Shape::line(
        vec![
            at(center, unit, 2.5, -1.2),
            at(center, unit, 7.0, -3.6),
            at(center, unit, 7.0, 3.6),
            at(center, unit, 2.5, 1.2),
        ],
        stroke,
    ));
}

/// A video camera: a video call, or the own camera is on.
pub(crate) fn camera(painter: &egui::Painter, center: Pos2, size: f32, color: Color32) {
    camera_body(painter, center, size / 16.0, Stroke::new(1.5, color));
}

/// A video camera with a slash: the own camera is off.
pub(crate) fn camera_off(painter: &egui::Painter, center: Pos2, size: f32, color: Color32) {
    let stroke = Stroke::new(1.5, color);
    camera_body(painter, center, size / 16.0, stroke);
    slash(painter, center, size / 16.0, stroke);
}

fn slash(painter: &egui::Painter, center: Pos2, unit: f32, stroke: Stroke) {
    painter.line_segment(
        [at(center, unit, -6.5, -6.5), at(center, unit, 6.5, 6.5)],
        stroke,
    );
}

fn microphone_body(painter: &egui::Painter, center: Pos2, unit: f32, stroke: Stroke) {
    painter.rect_stroke(
        egui::Rect::from_min_max(at(center, unit, -2.3, -7.0), at(center, unit, 2.3, 1.5)),
        2.3 * unit,
        stroke,
        egui::StrokeKind::Middle,
    );
    let arc = (0..=8)
        .map(|step| {
            let angle = std::f32::consts::PI * step as f32 / 8.0;
            at(center, unit, 4.8 * angle.cos(), 4.8 * angle.sin() - 0.8)
        })
        .collect();
    painter.add(Shape::line(arc, stroke));
    painter.line_segment(
        [at(center, unit, 0.0, 4.0), at(center, unit, 0.0, 6.8)],
        stroke,
    );
}

/// A microphone: the other person hears the user.
pub(crate) fn microphone(painter: &egui::Painter, center: Pos2, size: f32, color: Color32) {
    microphone_body(painter, center, size / 16.0, Stroke::new(1.5, color));
}

/// A microphone with a slash: it is off.
pub(crate) fn microphone_off(painter: &egui::Painter, center: Pos2, size: f32, color: Color32) {
    let stroke = Stroke::new(1.5, color);
    microphone_body(painter, center, size / 16.0, stroke);
    slash(painter, center, size / 16.0, stroke);
}

/// Two corners that point out: the large view of a call.
pub(crate) fn enlarge(painter: &egui::Painter, center: Pos2, size: f32, color: Color32) {
    corners(painter, center, size / 16.0, 5.5, 1.2, color);
}

/// Two corners that point in: the small view of a call.
pub(crate) fn shrink(painter: &egui::Painter, center: Pos2, size: f32, color: Color32) {
    corners(painter, center, size / 16.0, 1.2, 5.5, color);
}

/// A small window over the corner of a large one: the floating call view.
pub(crate) fn float(painter: &egui::Painter, center: Pos2, size: f32, color: Color32) {
    let stroke = Stroke::new(1.5, color);
    let unit = size / 16.0;
    painter.add(Shape::line(
        vec![
            at(center, unit, -1.0, 4.5),
            at(center, unit, -7.0, 4.5),
            at(center, unit, -7.0, -5.5),
            at(center, unit, 7.0, -5.5),
            at(center, unit, 7.0, -0.5),
        ],
        stroke,
    ));
    painter.rect_filled(
        egui::Rect::from_min_max(at(center, unit, 0.8, 1.2), at(center, unit, 7.4, 6.2)),
        unit,
        color,
    );
}

/// Two arrows on one diagonal, with the points at `tip` and the ends of the
/// lines at `tail`.
fn corners(painter: &egui::Painter, center: Pos2, unit: f32, tip: f32, tail: f32, color: Color32) {
    let stroke = Stroke::new(1.5, color);
    let barb = if tip > tail { tip - 4.0 } else { tip + 4.0 };
    for side in [-1.0, 1.0] {
        let point = |x: f32, y: f32| at(center, unit, x * side, -y * side);
        painter.line_segment([point(tail, tail), point(tip, tip)], stroke);
        painter.add(Shape::line(
            vec![point(barb, tip), point(tip, tip), point(tip, barb)],
            stroke,
        ));
    }
}

/// The mark of a protocol, for a tile or a badge. Filled shapes so a 12 px
/// badge still reads. `color` is the mark and `cut` is the color behind it:
/// a detail inside the mark has the `cut` color, so it looks like a hole.
pub(crate) fn protocol(
    painter: &egui::Painter,
    center: Pos2,
    size: f32,
    protocol: ProtocolId,
    color: Color32,
    cut: Color32,
) {
    // Every account of a protocol has the same mark (ADR 0014).
    match protocol.kind() {
        ProtocolKind::Telegram => telegram(painter, center, size, color, cut),
        ProtocolKind::WhatsApp => whatsapp(painter, center, size, color, cut),
        ProtocolKind::Signal => signal(painter, center, size, color, cut),
        ProtocolKind::Discord => discord(painter, center, size, color, cut),
        ProtocolKind::Slack => slack(painter, center, size, color),
    }
}

/// A rounded square with a top-to-bottom gradient: the tile behind a
/// protocol mark.
///
/// A mesh has no feathered edge. So a flat rounded square in the middle
/// color paints first, and the gradient mesh sits half a pixel inside it.
pub(crate) fn gradient_tile(
    painter: &egui::Painter,
    rect: egui::Rect,
    corner: f32,
    top: Color32,
    bottom: Color32,
) {
    painter.rect_filled(
        rect,
        egui::CornerRadius::same(corner.round().clamp(0.0, 255.0) as u8),
        mix(top, bottom, 0.5),
    );
    let inner = rect.shrink(0.5);
    let radius = (corner - 0.5).max(0.0);
    let mut mesh = egui::Mesh::default();
    let shade = |pos: Pos2| mix(top, bottom, (pos.y - inner.top()) / inner.height());
    mesh.colored_vertex(inner.center(), shade(inner.center()));
    let corners = [
        (inner.right_bottom() - Vec2::splat(radius), 0.0),
        (inner.left_bottom() + Vec2::new(radius, -radius), 90.0),
        (inner.left_top() + Vec2::splat(radius), 180.0),
        (inner.right_top() + Vec2::new(-radius, radius), 270.0),
    ];
    for (center, start) in corners {
        for pos in arc(center, radius, start, start + 90.0, CORNER_STEPS) {
            mesh.colored_vertex(pos, shade(pos));
        }
    }
    let rim = mesh.vertices.len() as u32 - 1;
    for index in 0..rim {
        mesh.add_triangle(0, 1 + index, 1 + (index + 1) % rim);
    }
    painter.add(Shape::mesh(mesh));
}

/// Line segments in each corner of a gradient tile.
const CORNER_STEPS: usize = 8;

/// Points on a circle from `from` to `to` degrees. 0 points right and 90
/// points down, because y grows down on the screen.
fn arc(center: Pos2, radius: f32, from: f32, to: f32, steps: usize) -> Vec<Pos2> {
    (0..=steps)
        .map(|step| {
            let angle = egui::lerp(from..=to, step as f32 / steps as f32).to_radians();
            center + Vec2::new(angle.cos(), angle.sin()) * radius
        })
        .collect()
}

/// A paper plane that points up-right: Telegram-like.
///
/// A wing, a body under it, and a small tail fin. The parts do not overlap
/// much, and each one is opaque: a part with alpha showed a seam where two
/// feathered edges met.
fn telegram(painter: &egui::Painter, center: Pos2, size: f32, color: Color32, cut: Color32) {
    let unit = size / 16.0;
    let nose = at(center, unit, 6.6, -5.6);
    let wing = at(center, unit, -6.8, -0.6);
    let fold = at(center, unit, -1.6, 1.7);
    let keel = at(center, unit, 2.0, 6.2);
    let fin = at(center, unit, -1.2, 5.6);
    let shade = mix(color, cut, 0.3);
    painter.add(Shape::convex_polygon(
        vec![fold, at(center, unit, 0.4, 3.6), fin],
        mix(color, cut, 0.5),
        Stroke::NONE,
    ));
    painter.add(Shape::convex_polygon(
        vec![fold, nose, keel],
        shade,
        Stroke::NONE,
    ));
    painter.add(Shape::convex_polygon(
        vec![wing, nose, fold],
        color,
        Stroke::NONE,
    ));
}

/// A square speech bubble with a phone handset: WhatsApp-like. The square
/// body and the tail on the right keep it apart from the brand mark.
fn whatsapp(painter: &egui::Painter, center: Pos2, size: f32, color: Color32, cut: Color32) {
    let unit = size / 16.0;
    let body =
        egui::Rect::from_center_size(at(center, unit, 0.0, -0.9), Vec2::new(13.0, 11.4) * unit);
    painter.rect_filled(
        body,
        egui::CornerRadius::same((4.2 * unit).round().clamp(1.0, 255.0) as u8),
        color,
    );
    painter.add(Shape::convex_polygon(
        vec![
            at(center, unit, 1.6, 4.2),
            at(center, unit, 6.0, 7.2),
            at(center, unit, 5.6, 1.6),
        ],
        color,
        Stroke::NONE,
    ));
    // The handset is one arc with a round end on each side. Keep it thick
    // enough that a small badge still shows it.
    let width = (1.4 * unit).max(1.1);
    let handset = arc(at(center, unit, 1.3, -2.3), 3.8 * unit, 83.0, 186.0, 12);
    let ends = [handset[0], handset[handset.len() - 1]];
    painter.add(Shape::line(handset, Stroke::new(width, cut)));
    for end in ends {
        painter.circle_filled(end, width * 0.85, cut);
    }
}

/// Under this size a mark has no fine detail: a badge on an avatar.
const DETAIL_MIN: f32 = 12.0;

/// A round speech bubble with a ring in it: Signal-like.
fn signal(painter: &egui::Painter, center: Pos2, size: f32, color: Color32, cut: Color32) {
    let unit = size / 16.0;
    let middle = at(center, unit, 0.3, -0.6);
    painter.circle_filled(middle, 6.5 * unit, color);
    painter.add(Shape::convex_polygon(
        vec![
            at(center, unit, -5.6, 2.2),
            at(center, unit, -6.8, 6.9),
            at(center, unit, -2.0, 5.5),
        ],
        color,
        Stroke::NONE,
    ));
    if size >= DETAIL_MIN {
        painter.circle_stroke(middle, 4.0 * unit, Stroke::new(1.1 * unit, cut));
    }
}

/// A game controller with two round buttons: Discord-like without the brand
/// asset.
///
/// The body and the two grips are separate convex fills.
fn discord(painter: &egui::Painter, center: Pos2, size: f32, color: Color32, cut: Color32) {
    let unit = size / 16.0;
    let body =
        egui::Rect::from_center_size(at(center, unit, 0.0, -0.9), Vec2::new(13.6, 8.0) * unit);
    painter.rect_filled(
        body,
        egui::CornerRadius::same((3.6 * unit).round().clamp(1.0, 255.0) as u8),
        color,
    );
    for side in [-1.0, 1.0] {
        painter.circle_filled(at(center, unit, 4.2 * side, 2.3), 3.0 * unit, color);
        painter.circle_filled(at(center, unit, 2.7 * side, -0.4), 1.45 * unit, cut);
    }
}

/// Four pills in a pinwheel hash: Slack-like.
fn slack(painter: &egui::Painter, center: Pos2, size: f32, color: Color32) {
    let unit = size / 16.0;
    let corner = (1.4 * unit).round().clamp(1.0, 255.0) as u8;
    let bar = |painter: &egui::Painter, x: f32, y: f32, w: f32, h: f32| {
        painter.rect_filled(
            egui::Rect::from_center_size(at(center, unit, x, y), Vec2::new(w, h) * unit),
            egui::CornerRadius::same(corner),
            color,
        );
    };
    bar(painter, -2.5, -3.1, 2.8, 8.0);
    bar(painter, 2.5, 3.1, 2.8, 8.0);
    bar(painter, -3.1, 2.5, 8.0, 2.8);
    bar(painter, 3.1, -2.5, 8.0, 2.8);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_protocol_mark_paints() {
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(64.0, 64.0),
            )),
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let center = ui.max_rect().center();
                for id in ProtocolId::ALL {
                    protocol(
                        ui.painter(),
                        center,
                        24.0,
                        id,
                        Color32::WHITE,
                        Color32::BLUE,
                    );
                    protocol(
                        ui.painter(),
                        center,
                        9.0,
                        id,
                        Color32::BLACK,
                        Color32::WHITE,
                    );
                    gradient_tile(
                        ui.painter(),
                        egui::Rect::from_center_size(center, Vec2::splat(36.0)),
                        10.0,
                        Color32::RED,
                        Color32::BLUE,
                    );
                }
            });
        });
        output.textures_delta.clear();
    }
}
