//! The menu of one message: a right click on its bubble. It offers only what
//! the protocol of the message allows (`MessageActions`): reply, an emoji
//! reaction (six emoji, and "More reactions" for the picker), copy, edit, forward, select (to forward more than one), and
//! delete. The reactions of a message show under
//! its bubble, and a reply shows the message it answers.

use eframe::egui::{self, RichText};
use thinwire_core::{Intent, View};
use thinwire_protocol::{ChatMessage, MessageActions, PersonId, ProtocolId, Reaction};

use super::theme::{self, radius, space};

/// The emoji row of the menu.
pub(crate) const QUICK_REACTIONS: [&str; 6] = ["👍", "❤️", "😂", "😮", "😢", "🙏"];

/// The side of the "More reactions" icon after the emoji row.
const MORE_SIDE: f32 = 22.0;

/// The longest quote of a replied message, in characters.
const QUOTE_CHARS: usize = 80;

/// The width of the accent bar beside a quote.
const QUOTE_BAR: f32 = 3.0;
/// The space between the text of a quote and the top and bottom of its fill.
const QUOTE_PAD_Y: f32 = space::XS;
/// The space between the text of a quote and the right edge of its fill.
const QUOTE_PAD_X: f32 = space::S;

/// One message, as the menu needs it.
pub(crate) struct Target<'a> {
    pub(crate) protocol: ProtocolId,
    pub(crate) conversation_id: &'a str,
    pub(crate) message_id: &'a str,
    pub(crate) body: &'a str,
    pub(crate) outbound: bool,
    pub(crate) reactions: &'a [Reaction],
    /// An own text message that the server has (`state::can_edit`).
    pub(crate) editable: bool,
    /// A message that the server has (`state::can_forward`).
    pub(crate) forwardable: bool,
}

impl Target<'_> {
    fn react(&self, emoji: &str, add: bool) -> Intent {
        Intent::React {
            protocol: self.protocol,
            conversation_id: self.conversation_id.to_owned(),
            message_id: self.message_id.to_owned(),
            emoji: emoji.to_owned(),
            add,
        }
    }

    fn mine(&self, emoji: &str) -> bool {
        self.reactions
            .iter()
            .any(|reaction| reaction.mine && reaction.emoji == emoji)
    }
}

/// The delete choices of one message: for this account, for every member,
/// or both.
fn delete_choices(actions: MessageActions, outbound: bool) -> (bool, bool) {
    (
        actions.delete_for_me,
        actions.delete_for_everyone && outbound,
    )
}

/// The menu opens on a right click anywhere in `line`: the bubble and the
/// empty part of its line. The text, the links, and the photo keep their own
/// clicks.
pub(crate) fn attach(
    line: &egui::Response,
    target: &Target<'_>,
    actions: MessageActions,
    out: &mut Vec<Intent>,
) {
    line.container_context_menu(|ui| menu(ui, target, actions, out));
}

fn menu(ui: &mut egui::Ui, target: &Target<'_>, actions: MessageActions, out: &mut Vec<Intent>) {
    if actions.react {
        ui.horizontal(|ui| {
            for emoji in QUICK_REACTIONS {
                let mine = target.mine(emoji);
                let response = ui
                    .add(egui::Button::selectable(
                        mine,
                        RichText::new(emoji).size(18.0),
                    ))
                    .on_hover_text(if mine { "Remove reaction" } else { "React" });
                if response.clicked() {
                    out.push(target.react(emoji, !mine));
                    ui.close();
                }
            }
            // The fonts of the app have no plus icon, so the mark is
            // painted. The picker opens over the window.
            let side = ui.spacing().interact_size.y.max(MORE_SIDE);
            let (rect, response) =
                ui.allocate_exact_size(egui::vec2(side, side), egui::Sense::click());
            response.widget_info(|| {
                egui::WidgetInfo::labeled(egui::Role::Button, true, "More reactions")
            });
            let visuals = ui.style().interact(&response);
            if response.hovered() || response.has_focus() {
                ui.painter()
                    .rect_filled(rect, visuals.corner_radius, visuals.weak_bg_fill);
            }
            super::icons::plus(ui.painter(), rect.center(), MORE_SIDE, visuals.text_color());
            if response.on_hover_text("More reactions").clicked() {
                super::emoji_picker::open(
                    ui.ctx(),
                    target.protocol,
                    target.conversation_id,
                    target.message_id,
                );
                ui.close();
            }
        });
        ui.separator();
    }
    if actions.reply && ui.button("Reply").clicked() {
        out.push(Intent::ReplyTo {
            protocol: target.protocol,
            conversation_id: target.conversation_id.to_owned(),
            message_id: target.message_id.to_owned(),
        });
        ui.close();
    }
    if !target.body.is_empty() && ui.button("Copy text").clicked() {
        ui.ctx().copy_text(target.body.to_owned());
        ui.close();
    }
    if actions.edit && target.editable && ui.button("Edit").clicked() {
        out.push(Intent::EditMessage {
            protocol: target.protocol,
            conversation_id: target.conversation_id.to_owned(),
            message_id: target.message_id.to_owned(),
        });
        ui.memory_mut(|memory| memory.request_focus(egui::Id::unique("thread-compose")));
        ui.close();
    }
    if actions.forward && target.forwardable {
        if ui.button("Forward…").clicked() {
            out.push(Intent::OpenForward {
                protocol: target.protocol,
                conversation_id: target.conversation_id.to_owned(),
                message_id: Some(target.message_id.to_owned()),
            });
            ui.close();
        }
        if ui.button("Select").clicked() {
            out.push(Intent::SelectMessage {
                protocol: target.protocol,
                conversation_id: target.conversation_id.to_owned(),
                message_id: target.message_id.to_owned(),
            });
            ui.close();
        }
    }
    let (me, everyone) = delete_choices(actions, target.outbound);
    if (me || everyone) && ui.button("Delete…").clicked() {
        let ask = DeleteAsk {
            protocol: target.protocol,
            conversation_id: target.conversation_id.to_owned(),
            message_id: target.message_id.to_owned(),
            me,
            everyone,
            for_everyone: !me,
        };
        ui.ctx().data_mut(|data| data.insert_temp(ask_id(), ask));
        ui.close();
    }
}

/// The reactions under a bubble. A click on one adds or removes the reaction
/// of this account, when the protocol allows it. The tooltip of a reaction
/// names the people who chose it, as far as the protocol tells.
pub(crate) fn reactions(
    ui: &mut egui::Ui,
    target: &Target<'_>,
    actions: MessageActions,
    out: &mut Vec<Intent>,
) {
    if target.reactions.is_empty() {
        return;
    }
    let palette = theme::palette(ui);
    let layout = if target.outbound {
        egui::Layout::right_to_left(egui::Align::Center)
    } else {
        egui::Layout::left_to_right(egui::Align::Center)
    };
    ui.add_space(space::XS / 2.0);
    ui.allocate_ui_with_layout(
        egui::vec2(
            ui.available_width(),
            ui.text_style_height(&egui::TextStyle::Body),
        ),
        layout,
        |ui| {
            ui.spacing_mut().item_spacing.x = space::XS;
            let ordered: Vec<&Reaction> = if target.outbound {
                target.reactions.iter().rev().collect()
            } else {
                target.reactions.iter().collect()
            };
            for reaction in ordered {
                let label = if reaction.count > 1 {
                    format!("{} {}", reaction.emoji, reaction.count)
                } else {
                    reaction.emoji.clone()
                };
                let chip = egui::Button::new(RichText::new(label).small().color(palette.text))
                    .selected(reaction.mine)
                    .fill(palette.surface)
                    .corner_radius(radius::PILL)
                    .small();
                let mut response = ui.add(chip);
                if let Some(people) = reaction.people() {
                    // Who chose it: "You", then the names that the protocol sent.
                    response = response.on_hover_text(format!("{} {people}", reaction.emoji));
                }
                if actions.react && response.clicked() {
                    out.push(target.react(&reaction.emoji, !reaction.mine));
                }
            }
        },
    );
}

/// The message that a reply answers, at the top of its bubble. The bubble
/// paints its fill ([`Quote::paint`]) when its width is known, and makes the
/// block a click target. A message that is not in the thread shows the
/// quote that the reply carries (`carried`), else "An older message".
/// `person` is the id and the name of the other person who wrote it.
///
/// In a bubble of another person in a group chat, the bar and the name of
/// the quote have the color of the quoted sender ([`theme::sender_ink`]),
/// as the name over a bubble of that sender has. A quote of an own message
/// keeps the accent.
pub(crate) fn quote(
    ui: &mut egui::Ui,
    replied: Option<&ChatMessage>,
    carried: Option<&thinwire_protocol::ReplyQuote>,
    person: Option<(&PersonId, &str)>,
    outbound: bool,
    group: bool,
) -> Quote {
    let palette = theme::palette(ui);
    let name = person.map_or("", |(_, name)| name);
    let (sender, snippet, own) = match (replied, carried) {
        (Some(message), _) => (
            if message.outbound { "You" } else { name },
            snippet(&message.body),
            message.outbound,
        ),
        (None, Some(quote)) => (name, snippet(&quote.text), false),
        (None, None) => ("", "An older message".to_owned(), false),
    };
    let (bar, name, text) = if outbound {
        (palette.on_out, palette.on_out, palette.out_meta)
    } else if group
        && !own
        && let Some((id, _)) = person
    {
        let ink = theme::sender_ink(id, ui.visuals().dark_mode);
        (ink, ink, palette.text2)
    } else {
        (palette.accent, palette.accent, palette.text2)
    };
    // The fill goes under the quote: its shape is added first and set when
    // the width of the bubble is known (`Quote::paint`).
    let under = ui.painter().add(egui::Shape::Noop);
    let rect = lined(ui, bar, |ui| {
        // The right space of the fill stays inside the bubble.
        ui.set_max_width((ui.available_width() - QUOTE_PAD_X).max(0.0));
        ui.add_space(QUOTE_PAD_Y);
        if !sender.is_empty() {
            ui.label(
                RichText::new(sender)
                    .small()
                    .family(theme::semibold())
                    .color(name),
            );
        }
        ui.add(egui::Label::new(RichText::new(snippet).small().color(text)).truncate());
        ui.add_space(QUOTE_PAD_Y);
    });
    ui.expand_to_include_x(rect.max.x + QUOTE_PAD_X);
    ui.add_space(space::XS);
    Quote {
        rect,
        under,
        fill: theme::quote_fill(ui.visuals().dark_mode, outbound),
    }
}

/// The quote of a reply, drawn, with its fill still to paint.
pub(crate) struct Quote {
    rect: egui::Rect,
    under: egui::layers::ShapeIdx,
    fill: egui::Color32,
}

impl Quote {
    /// Paints the fill of the quote from its bar to `right`, the right edge
    /// of the bubble content, and gives the rect of the block. The text of a
    /// quote that is the widest part of the bubble keeps [`QUOTE_PAD_X`] to
    /// the edge of the fill.
    pub(crate) fn paint(&self, ui: &egui::Ui, right: f32) -> egui::Rect {
        let block = egui::Rect::from_min_max(self.rect.min, egui::pos2(right, self.rect.max.y));
        ui.painter().set(
            self.under,
            egui::Shape::rect_filled(block, egui::CornerRadius::same(4), self.fill),
        );
        block
    }
}

/// The line over the compose field: the message that the next send answers,
/// or the message that the compose field edits. Its button cancels the reply
/// or the edit.
pub(crate) fn reply_bar(ui: &mut egui::Ui, snapshot: &View<'_>, out: &mut Vec<Intent>) {
    let (message, title, hover, cancel) = if let Some(message) = snapshot.edit_target() {
        (
            message,
            "Edit message".to_owned(),
            "Cancel edit",
            Intent::CancelEdit,
        )
    } else if let Some(message) = snapshot.reply_target() {
        (
            message,
            format!("Reply to {}", snapshot.sender_name(message)),
            "Cancel reply",
            Intent::CancelReply,
        )
    } else {
        return;
    };
    let palette = theme::palette(ui);
    ui.horizontal(|ui| {
        let width = (ui.available_width() - 32.0).max(0.0);
        ui.allocate_ui_with_layout(
            egui::vec2(width, reply_bar_height(ui, snapshot)),
            egui::Layout::top_down(egui::Align::Min),
            |ui| {
                lined(ui, palette.accent, |ui| {
                    ui.label(
                        RichText::new(title)
                            .small()
                            .family(theme::semibold())
                            .color(palette.accent),
                    );
                    ui.add(
                        egui::Label::new(
                            RichText::new(snippet(&message.body))
                                .small()
                                .color(palette.text2),
                        )
                        .truncate(),
                    );
                });
            },
        );
        // The fonts of the app have no cross glyph, so the mark is painted.
        // Its name for a screen reader is the action.
        let (rect, response) = ui.allocate_exact_size(egui::vec2(24.0, 24.0), egui::Sense::click());
        response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, hover));
        let ink = if response.hovered() {
            palette.text
        } else {
            palette.text2
        };
        super::icons::cross(ui.painter(), rect.center(), 24.0, ink);
        if response.on_hover_text(hover).clicked() {
            out.push(cancel);
        }
    });
    ui.add_space(space::XS);
}

/// The height of [`reply_bar`]: nothing when no reply or edit is open.
pub(crate) fn reply_bar_height(ui: &egui::Ui, snapshot: &View<'_>) -> f32 {
    if snapshot.reply_target().is_none() && snapshot.edit_target().is_none() {
        return 0.0;
    }
    let line = ui.text_style_height(&egui::TextStyle::Small);
    line * 2.0 + ui.spacing().item_spacing.y + space::XS
}

/// Text in a column with a thin bar on its left.
fn lined(ui: &mut egui::Ui, bar: egui::Color32, add: impl FnOnce(&mut egui::Ui)) -> egui::Rect {
    let response = ui
        .horizontal(|ui| {
            ui.add_space(QUOTE_BAR + space::S);
            ui.vertical(add);
        })
        .response;
    let rect = response.rect;
    ui.painter().rect_filled(
        egui::Rect::from_min_size(rect.min, egui::vec2(QUOTE_BAR, rect.height())),
        egui::CornerRadius::same(1),
        bar,
    );
    rect
}

/// The first line of `body`, at most [`QUOTE_CHARS`] characters.
fn snippet(body: &str) -> String {
    let line = body
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("");
    let line = line.trim();
    if line.is_empty() {
        return "Media".to_owned();
    }
    let mut text: String = line.chars().take(QUOTE_CHARS).collect();
    if line.chars().count() > QUOTE_CHARS {
        text.push('…');
    }
    text
}

/// The delete question of one message, while it is open.
#[derive(Clone, Debug)]
struct DeleteAsk {
    protocol: ProtocolId,
    conversation_id: String,
    message_id: String,
    /// Delete for this account is possible.
    me: bool,
    /// Delete for every member is possible.
    everyone: bool,
    /// The state of the "Also delete for everyone" box.
    for_everyone: bool,
}

fn ask_id() -> egui::Id {
    egui::Id::unique("thinwire-delete-ask")
}

/// Close the delete question, as Esc does. `true` when it was open.
pub(crate) fn take_escape(ctx: &egui::Context) -> bool {
    let open = ctx.data(|data| data.get_temp::<DeleteAsk>(ask_id()).is_some());
    if open {
        ctx.data_mut(|data| data.remove::<DeleteAsk>(ask_id()));
    }
    open
}

/// The delete question over the window, when the menu opened it.
pub(crate) fn delete_dialog(ctx: &egui::Context, out: &mut Vec<Intent>) {
    let Some(mut ask) = ctx.data(|data| data.get_temp::<DeleteAsk>(ask_id())) else {
        return;
    };
    let mut answer = None;
    let modal = super::theme::dialog(ctx, ask_id().with("modal")).show(ctx, |ui| {
        ui.set_width(300.0);
        ui.label(RichText::new("Delete this message?").strong());
        ui.add_space(space::S);
        if ask.me && ask.everyone {
            theme::checkbox(ui, true, &mut ask.for_everyone, "Also delete for everyone");
        } else if ask.everyone {
            ui.label("Every member of the chat loses it.");
        } else {
            ui.label("Only this account loses it. The others keep it.");
        }
        ui.add_space(space::M);
        ui.horizontal(|ui| {
            if ui.button("Delete").clicked() {
                answer = Some(true);
            }
            if ui.button("Cancel").clicked() {
                answer = Some(false);
            }
        });
    });
    if answer.is_none() && modal.should_close() {
        answer = Some(false);
    }
    match answer {
        Some(delete) => {
            if delete {
                out.push(Intent::DeleteMessage {
                    protocol: ask.protocol,
                    conversation_id: ask.conversation_id.clone(),
                    message_id: ask.message_id.clone(),
                    for_everyone: ask.for_everyone || !ask.me,
                });
            }
            ctx.data_mut(|data| data.remove::<DeleteAsk>(ask_id()));
        }
        None => {
            ctx.data_mut(|data| data.insert_temp(ask_id(), ask));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_snippet_is_the_first_line_and_short() {
        assert_eq!(snippet("\nHello\nworld"), "Hello");
        assert_eq!(snippet(""), "Media");
        let long = "a".repeat(QUOTE_CHARS + 5);
        assert_eq!(snippet(&long).chars().count(), QUOTE_CHARS + 1);
    }

    #[test]
    fn delete_for_everyone_needs_an_own_message() {
        assert_eq!(delete_choices(MessageActions::ALL, false), (true, false));
        assert_eq!(delete_choices(MessageActions::ALL, true), (true, true));
        assert_eq!(delete_choices(MessageActions::NONE, true), (false, false));
    }
}
