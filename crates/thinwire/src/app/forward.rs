//! Forward of one or more messages (#512): the selection bar over the
//! compose field, and the chat picker. The core keeps the selection and the
//! picker. This module draws them and sends intents.

use eframe::egui::{self, RichText};
use thinwire_core::state::ForwardPicker;
use thinwire_core::{Intent, SecretText, View};
use thinwire_protocol::{ChatTopic, Conversation};

use super::icons;
use super::theme::{self, space};

/// The width of the forward picker.
const PICKER_WIDTH: f32 = 340.0;

/// The tallest list of chats in the picker before it scrolls.
const PICKER_LIST_HEIGHT: f32 = 320.0;

fn picker_id() -> egui::Id {
    egui::Id::unique("thinwire-forward-picker")
}

/// "1 selected", "3 selected".
fn selected_text(count: usize) -> String {
    format!("{count} selected")
}

/// The title of the picker.
fn picker_title(count: usize) -> String {
    if count == 1 {
        "Forward message".to_owned()
    } else {
        format!("Forward {count} messages")
    }
}

/// The bar over the compose field while messages of the open thread are
/// selected: the count, Forward, and Cancel.
pub(crate) fn selection_bar(ui: &mut egui::Ui, snapshot: &View<'_>, out: &mut Vec<Intent>) {
    let count = snapshot.selected_for_forward().len();
    if count == 0 {
        return;
    }
    let Some(conversation_id) = snapshot.pane.conversation.clone() else {
        return;
    };
    let palette = theme::palette(ui);
    ui.horizontal(|ui| {
        ui.label(
            RichText::new(selected_text(count))
                .small()
                .family(theme::semibold())
                .color(palette.accent),
        );
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui
                .button("Cancel")
                .on_hover_text("End the selection")
                .clicked()
            {
                out.push(Intent::ClearSelection);
            }
            if ui.button("Forward…").clicked() {
                out.push(Intent::OpenForward {
                    protocol: snapshot.pane.protocol,
                    conversation_id,
                    message_id: None,
                });
            }
        });
    });
    ui.add_space(space::XS);
}

/// The height of [`selection_bar`]: nothing when no message is selected.
pub(crate) fn selection_bar_height(ui: &egui::Ui, snapshot: &View<'_>) -> f32 {
    if snapshot.selected_for_forward().is_empty() {
        return 0.0;
    }
    ui.spacing().interact_size.y + ui.spacing().item_spacing.y + space::XS
}

/// Close the picker, or end the selection, as Esc does. `true` when one of
/// them was open.
pub(crate) fn take_escape(snapshot: &View<'_>, out: &mut Vec<Intent>) -> bool {
    if snapshot.forward_picker().is_some() {
        out.push(Intent::CancelForward);
        return true;
    }
    if snapshot.selecting() {
        out.push(Intent::ClearSelection);
        return true;
    }
    false
}

/// The chat picker over the window, while it is open. A click on a chat
/// forwards to it. A click on a chat with topics shows its topics: a click
/// on a topic forwards to it, and "New topic" makes a topic and forwards
/// into it.
pub(crate) fn picker(ctx: &egui::Context, snapshot: &View<'_>, out: &mut Vec<Intent>) {
    let Some(picker) = snapshot.forward_picker() else {
        return;
    };
    let mut cancel = false;
    let modal = super::theme::dialog(ctx, picker_id()).show(ctx, |ui| {
        ui.set_width(PICKER_WIDTH);
        ui.label(RichText::new(picker_title(picker.count)).strong());
        ui.add_space(space::S);
        match picker.topic_chat {
            Some(chat) => topic_step(ui, chat, &picker.topics, out),
            None => chat_step(ui, &picker, out),
        }
        ui.add_space(space::M);
        if ui.button("Cancel").clicked() {
            cancel = true;
        }
    });
    if cancel || modal.should_close() {
        out.push(Intent::CancelForward);
    }
}

/// The first step: the search field and the chats.
fn chat_step(ui: &mut egui::Ui, picker: &ForwardPicker<'_>, out: &mut Vec<Intent>) {
    let palette = theme::palette(ui);
    let mut query = picker.query.to_owned();
    let field = ui.add(
        egui::TextEdit::singleline(&mut query)
            .id(picker_id().with("search"))
            .hint_text("Search chats")
            .desired_width(f32::INFINITY),
    );
    super::a11y::name(ui.ctx(), field.id, "Search chats");
    if ui.memory(|memory| memory.focused().is_none()) {
        field.request_focus();
    }
    if field.changed() {
        out.push(Intent::SetForwardQuery(SecretText::new(query)));
    }
    ui.add_space(space::S);
    egui::ScrollArea::vertical()
        .id_salt("forward-chats")
        .max_height(PICKER_LIST_HEIGHT)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            if picker.targets.is_empty() {
                ui.label(RichText::new("No chat matches.").color(palette.text2));
            }
            for row in &picker.targets {
                let response = target_row(ui, Some(row), &row.title, row.has_topics, out);
                // The inbox row has the same title: name what this one does.
                response.widget_info(|| {
                    egui::WidgetInfo::labeled(
                        egui::Role::Button,
                        true,
                        format!("Forward to {}", row.title),
                    )
                });
                if response.clicked() {
                    out.push(Intent::ForwardTo {
                        conversation_id: row.id.clone(),
                    });
                }
            }
        });
}

/// The second step, for a chat with topics: Back, the topics, and a field
/// for a new topic.
fn topic_step(
    ui: &mut egui::Ui,
    chat: &Conversation,
    topics: &[&ChatTopic],
    out: &mut Vec<Intent>,
) {
    let palette = theme::palette(ui);
    ui.horizontal(|ui| {
        if ui
            .button("‹ Back")
            .on_hover_text("Show the chats again")
            .clicked()
        {
            out.push(Intent::ForwardBack);
        }
        ui.add(egui::Label::new(RichText::new(&chat.title).family(theme::semibold())).truncate());
    });
    ui.add_space(space::S);
    egui::ScrollArea::vertical()
        .id_salt("forward-topics")
        .max_height(PICKER_LIST_HEIGHT - NEW_TOPIC_HEIGHT)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            if topics.is_empty() {
                ui.label(
                    RichText::new("The topics of this chat are not loaded.").color(palette.text2),
                );
            }
            for topic in topics {
                let response = target_row(ui, None, &topic.name, false, out);
                response.widget_info(|| {
                    egui::WidgetInfo::labeled(
                        egui::Role::Button,
                        true,
                        format!("Forward to {}", topic.name),
                    )
                });
                if response.clicked() {
                    out.push(Intent::ForwardToTopic { topic: topic.topic });
                }
            }
        });
    ui.add_space(space::S);
    let name_id = picker_id().with(("new-topic", &chat.id));
    let mut name = ui
        .ctx()
        .data_mut(|data| data.get_temp::<String>(name_id))
        .unwrap_or_default();
    let mut create = false;
    ui.horizontal(|ui| {
        let button_width = NEW_TOPIC_BUTTON;
        let field = ui.add(
            egui::TextEdit::singleline(&mut name)
                .id(name_id.with("field"))
                .hint_text("New topic")
                .char_limit(TOPIC_NAME_CHARS)
                .desired_width(ui.available_width() - button_width - ui.spacing().item_spacing.x),
        );
        super::a11y::name(ui.ctx(), field.id, "New topic name");
        let enter = field.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter));
        let ready = !name.trim().is_empty();
        let button = ui.add_enabled(
            ready,
            egui::Button::new("Create").min_size(egui::vec2(button_width, 0.0)),
        );
        let button = button.on_hover_text("Make this topic and forward into it");
        create = ready && (button.clicked() || enter);
    });
    if create {
        out.push(Intent::ForwardToNewTopic {
            name: SecretText::new(std::mem::take(&mut name)),
        });
    }
    ui.ctx().data_mut(|data| data.insert_temp(name_id, name));
}

/// One row of the picker: the picture of a chat, or the tile of a topic,
/// then the name. A chat with topics has a chevron: it opens the topics.
fn target_row(
    ui: &mut egui::Ui,
    chat: Option<&Conversation>,
    title: &str,
    chevron: bool,
    out: &mut Vec<Intent>,
) -> egui::Response {
    let palette = theme::palette(ui);
    let width = ui.available_width();
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(width, ROW_HEIGHT), egui::Sense::click());
    let response = response.on_hover_cursor(egui::CursorIcon::PointingHand);
    let lit = response.hovered() || response.has_focus();
    let ring = if lit {
        palette.hover
    } else {
        ui.visuals().window_fill
    };
    if lit {
        ui.painter()
            .rect_filled(rect, egui::CornerRadius::same(theme::radius::ROW), ring);
    }
    let picture = egui::Rect::from_center_size(
        egui::pos2(rect.left() + space::S + PICTURE_SIDE * 0.5, rect.center().y),
        egui::vec2(PICTURE_SIDE, PICTURE_SIDE),
    );
    match chat {
        Some(chat) => super::photos::paint_avatar(
            ui,
            picture,
            chat.protocol,
            &chat.id,
            &chat.title,
            &chat.avatar,
            ring,
            out,
        ),
        None => {
            ui.painter()
                .rect_filled(picture, egui::CornerRadius::same(8), palette.sidebar);
            icons::hash(ui.painter(), picture.center(), 14.0, palette.text2);
        }
    }
    let right = if chevron {
        let center = egui::pos2(rect.right() - space::M, rect.center().y);
        icons::chevron_right(ui.painter(), center, 12.0, palette.text2);
        center.x - space::M
    } else {
        rect.right() - space::S
    };
    let left = picture.right() + space::M;
    let font = egui::TextStyle::Body.resolve(ui.style());
    let mut job = egui::text::LayoutJob::simple_singleline(title.to_owned(), font, palette.text);
    job.wrap = egui::text::TextWrapping::truncate_at_width((right - left).max(0.0));
    let galley = ui.painter().layout_job(job);
    let pos = egui::pos2(left, rect.center().y - galley.size().y * 0.5);
    ui.painter().galley(pos, galley, palette.text);
    response
}

/// The height of one row of the picker.
const ROW_HEIGHT: f32 = 44.0;

/// The side of the picture of a chat in the picker.
const PICTURE_SIDE: f32 = 32.0;

/// The space under the topics for the "New topic" line.
const NEW_TOPIC_HEIGHT: f32 = 40.0;

/// The width of the Create button of a new topic.
const NEW_TOPIC_BUTTON: f32 = 72.0;

/// The longest topic name of Telegram.
const TOPIC_NAME_CHARS: usize = 128;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_counts_read_as_words() {
        assert_eq!(selected_text(1), "1 selected");
        assert_eq!(picker_title(1), "Forward message");
        assert_eq!(picker_title(3), "Forward 3 messages");
    }
}
