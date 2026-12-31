//! The parts that every login screen has: Telegram, WhatsApp, and Signal.
//!
//! A login is one card in the middle of the window. It has the tile of the
//! service, a title, the step, the text of that step, and one main button.
//! A new login screen uses these parts, so all of them have one look.

use std::hash::Hash;

use eframe::egui::{self, RichText};
use thinwire_core::state::UserError;
use thinwire_protocol::{ProtocolId, ProtocolKind};

use super::theme::{self, radius, space};
use super::{motion, ui};

/// The height of the main button and of the waiting line in its place.
const BUTTON_HEIGHT: f32 = 40.0;

/// The part of the spare height that goes over the card.
const OVER_CARD: f32 = 0.4;

/// A full-window login screen with Back at the top left. `true` when the
/// user leaves it, with Back or Esc. Each `step` has its own scroll place.
#[cfg(any(feature = "whatsapp-web", feature = "signal-local"))]
pub(super) fn window(
    ui: &mut egui::Ui,
    step: impl Hash + std::fmt::Debug,
    add: impl FnOnce(&mut egui::Ui, f32),
) -> bool {
    let frame = egui::Frame::central_panel(ui.style())
        .fill(theme::palette(ui).bg)
        .inner_margin(0.0);
    egui::CentralPanel::default()
        .frame(frame)
        .show(ui, |ui| {
            // Esc closes an open menu or the device box first.
            let escape = ui.input(|input| input.key_pressed(egui::Key::Escape))
                && !ui::menu_takes_escape(ui.ctx())
                && !super::call::take_escape(ui.ctx());
            let back = ui::back_button(ui);
            scroll(ui, step, add);
            back || escape
        })
        .inner
}

/// A card can be taller than a short window: a long error, or a notice that
/// wraps. It scrolls then, so the main button stays in reach. `add` gets the
/// height that is on screen. Inside a scroll area `available_height` is not.
pub(super) fn scroll(
    ui: &mut egui::Ui,
    salt: impl Hash + std::fmt::Debug,
    add: impl FnOnce(&mut egui::Ui, f32),
) {
    let room = (ui.available_height() - space::L * 2.0).max(0.0);
    egui::ScrollArea::vertical()
        .id_salt(salt)
        .auto_shrink([false, false])
        .show(ui, |ui| {
            egui::Frame::new()
                .inner_margin(egui::Margin::same(space::L as i8))
                .show(ui, |ui| add(ui, room));
        });
}

/// The card, in the middle of `room`. Its height is known from the last
/// frame. A card taller than `room` starts at the top.
pub(super) fn card(ui: &mut egui::Ui, room: f32, add: impl FnOnce(&mut egui::Ui)) {
    let id = ui.scope_id().with("login-card-height");
    let known = ui.data(|data| data.get_temp::<f32>(id).unwrap_or(0.0));
    ui.add_space(((room - known) * OVER_CARD).max(0.0));
    let response = ui.scope(|ui| theme::show_centered_card(ui, add)).response;
    ui.data_mut(|data| data.insert_temp(id, response.rect.height()));
}

/// The place of a screen in its login.
#[derive(Clone, Copy, Debug)]
pub(super) struct Step {
    pub now: usize,
    pub of: usize,
    /// "Step 1 of 3 · Phone".
    pub caption: &'static str,
}

/// The tile, the title, and the step.
pub(super) fn header(ui: &mut egui::Ui, kind: ProtocolKind, title: &str, step: Option<Step>) {
    let palette = theme::palette(ui);
    let (tile, _) = ui.allocate_exact_size(egui::vec2(44.0, 44.0), egui::Sense::hover());
    ui::paint_protocol_tile(ui, tile, ProtocolId::primary(kind), None);
    ui.add_space(space::M);
    ui.label(
        RichText::new(title)
            .text_style(theme::display())
            .color(palette.text),
    );
    if let Some(step) = step {
        step_progress(ui, step);
    }
}

/// One segment for each step, then the caption. The segments up to the
/// current step are filled with the accent.
fn step_progress(ui: &mut egui::Ui, step: Step) {
    let palette = theme::palette(ui);
    let card = if ui.visuals().dark_mode {
        palette.surface
    } else {
        palette.bg
    };
    let track = motion::mix(card, palette.text3, 0.35);
    ui.add_space(space::S);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = space::XS;
        for segment in 1..=step.of {
            let (rect, _) = ui.allocate_exact_size(egui::vec2(22.0, 4.0), egui::Sense::hover());
            let color = if segment <= step.now {
                palette.accent
            } else {
                track
            };
            ui.painter()
                .rect_filled(rect, egui::CornerRadius::same(2), color);
        }
        ui.add_space(space::XS);
        ui.label(RichText::new(step.caption).small().color(palette.text3));
    });
}

/// Text that says what to do in this step.
pub(super) fn text(ui: &mut egui::Ui, text: &str) {
    ui.label(
        RichText::new(text)
            .text_style(theme::secondary())
            .color(theme::palette(ui).text2),
    );
}

/// A line of less weight.
pub(super) fn small(ui: &mut egui::Ui, text: &str) {
    ui.label(RichText::new(text).small().color(theme::palette(ui).text3));
}

/// `true` in the first frame of a step, and in the first frame after a
/// change of `now`.
pub(super) fn changed<T: Clone + PartialEq + Send + Sync + 'static>(
    ui: &egui::Ui,
    key: egui::Id,
    now: T,
) -> bool {
    ui.data_mut(|data| {
        let same = data.get_temp::<T>(key).as_ref() == Some(&now);
        data.insert_temp(key, now);
        !same
    })
}

/// One text field of the full width. Returns the new text when the user
/// changed it. `name` is the accessible name: a placeholder is not one.
pub(super) fn field(
    ui: &mut egui::Ui,
    id: egui::Id,
    current: &str,
    name: &str,
    focus: bool,
    edit: impl FnOnce(&mut String) -> egui::TextEdit<'_>,
) -> Option<String> {
    let palette = theme::palette(ui);
    let margin = egui::Margin::symmetric(space::M as i8, space::M as i8);
    let focused = ui.memory(|memory| memory.has_focus(id));
    let ring = motion::toggle(ui.ctx(), id.with("ring"), focused, motion::STATE);
    let frame = theme::field_frame(palette, ring, margin);
    let width = ui.available_width();
    let changed = ui::edited(ui, current, name, |text| {
        edit(text).id(id).frame(frame).desired_width(width)
    });
    if focus {
        ui.memory_mut(|memory| memory.request_focus(id));
    }
    changed
}

/// The main button of a step. `true` on a click.
pub(super) fn primary(ui: &mut egui::Ui, label: &str, enabled: bool) -> bool {
    let palette = theme::palette(ui);
    ui.add_space(space::S);
    let (fill, ink) = if enabled {
        (palette.accent, palette.on_accent)
    } else {
        (palette.surface, palette.text3)
    };
    let size = egui::vec2(ui.available_width(), BUTTON_HEIGHT);
    let button = egui::Button::new(RichText::new(label).color(ink)).fill(fill);
    ui.add_enabled_ui(enabled, |ui| ui.add_sized(size, button))
        .inner
        .clicked()
}

/// The place of the main button while the service has not answered.
pub(super) fn waiting(ui: &mut egui::Ui, line: &str) {
    let palette = theme::palette(ui);
    ui.add_space(space::S);
    egui::Frame::new()
        .fill(palette.surface)
        .corner_radius(egui::CornerRadius::same(radius::CONTROL))
        .inner_margin(egui::Margin::symmetric(space::M as i8, space::S as i8))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.set_min_height(BUTTON_HEIGHT);
            ui.horizontal(|ui| {
                motion::spinner(ui);
                text(ui, line);
            });
        });
}

/// What went wrong, and what to do.
pub(super) fn problem(ui: &mut egui::Ui, error: &UserError) {
    let palette = theme::palette(ui);
    egui::Frame::new()
        .fill(motion::mix(palette.bg, palette.error, 0.12))
        .corner_radius(egui::CornerRadius::same(radius::ROW))
        .inner_margin(egui::Margin::symmetric(space::M as i8, space::S as i8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                RichText::new(&error.happened)
                    .text_style(theme::secondary())
                    .family(theme::semibold())
                    .color(palette.error),
            );
            text(ui, &error.why);
            text(ui, &format!("What to do: {}", error.next));
        });
}

/// The wait of a link that runs, or the state of its helper program. The
/// login screens draw no account row, so a start that takes long, a restart,
/// and a helper that stopped show here.
#[cfg(any(feature = "whatsapp-web", feature = "signal-local"))]
pub(super) fn helper_state(
    ui: &mut egui::Ui,
    notice: Option<thinwire_core::state::HelperNotice<'_>>,
    wait: Option<&str>,
) {
    let error = notice.as_ref().and_then(|notice| notice.error);
    let label = notice.as_ref().map(|notice| notice.label);
    if let Some(error) = error {
        ui.add_space(space::S);
        if let Some(label) = label {
            ui::note_box(ui, theme::palette(ui).warn, label);
        }
        problem(ui, error);
    } else if let Some(wait) = wait {
        waiting(ui, label.unwrap_or(wait));
    } else if let Some(label) = label {
        ui.add_space(space::S);
        ui::note_box(ui, theme::palette(ui).warn, label);
    }
}
