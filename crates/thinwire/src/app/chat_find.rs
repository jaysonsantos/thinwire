//! The in-chat find (Ctrl+F, Cmd+F on macOS) of the open thread (#514,
//! #535): a bar under the thread header that finds the text in this chat.
//!
//! The core has the search (`View::chat_find`): an account with
//! `message_search` searches this chat on the server, also older than
//! the loaded pages; the other accounts search their loaded messages.
//! A click on a result, or Enter in the field, opens the chat at the
//! message and loads older pages when the message is not loaded yet.
//!
//! The open state, the text, and the highlight live in the pane
//! (`Pane::find_open`, `Pane::chat_find`, `Pane::chat_find_highlight`),
//! so each pane of the split view has its own bar. This module keeps
//! only the one-frame focus request. No log line has a chat name or
//! the text.

use eframe::egui::{self, RichText};
use thinwire_core::{ChatFindHit, ChatFindView, Intent, View};

use super::theme::{self, space};

/// The AccessKit name of the find field.
pub(crate) const FIELD_NAME: &str = "Search in chat";
/// The line of a find with no message.
const NONE_FOUND: &str = "No matches";
/// The line while the request of the chat waits.
const SEARCHING: &str = "Searching…";
/// The width of the find field.
const FIELD_WIDTH: f32 = 260.0;
/// The tallest result list before it scrolls.
const LIST_HEIGHT: f32 = 180.0;
/// The inset of the bar, as of the thread header.
const INSET: f32 = 16.0;

fn field_id() -> egui::Id {
    egui::Id::unique("thinwire-chat-find-field")
}

fn focus_id() -> egui::Id {
    egui::Id::unique("thinwire-chat-find-focus")
}

/// The bar of this pane is open.
pub(crate) fn is_open(snapshot: &View<'_>) -> bool {
    snapshot.pane.find_open
}

/// Ctrl+F (Cmd+F on macOS) opens the bar, and a second press closes it.
/// Call it before a text field reads the keys of the frame. No chat open:
/// the key does nothing.
pub(crate) fn shortcut(ctx: &egui::Context, snapshot: &View<'_>, out: &mut Vec<Intent>) {
    if snapshot.pane.conversation.is_none() {
        return;
    }
    let pressed = ctx.input_mut(|input| input.consume_key(egui::Modifiers::COMMAND, egui::Key::F));
    if !pressed {
        return;
    }
    if is_open(snapshot) {
        out.push(Intent::SetChatFindOpen(false));
    } else {
        out.push(Intent::SetChatFindOpen(true));
        ctx.data_mut(|data| data.insert_temp(focus_id(), true));
    }
}

/// Close the bar, as Esc does. `true` when it was open.
pub(crate) fn take_escape(snapshot: &View<'_>, out: &mut Vec<Intent>) -> bool {
    if is_open(snapshot) {
        out.push(Intent::SetChatFindOpen(false));
        true
    } else {
        false
    }
}

/// The count of the find: the waiting line, no message, or the matches.
fn count(view: &ChatFindView) -> String {
    match view {
        ChatFindView::Off => String::new(),
        ChatFindView::Searching => SEARCHING.to_owned(),
        ChatFindView::Empty => NONE_FOUND.to_owned(),
        ChatFindView::Found(hits) if hits.len() == 1 => "1 match".to_owned(),
        ChatFindView::Found(hits) => format!("{} matches", hits.len()),
    }
}

/// One line of a result row: the time, then the sender, then the text
/// around the match. An own message has "You".
fn line(hit: &ChatFindHit, now: &jiff::ZonedDateTime) -> String {
    let sender = if hit.outbound {
        "You"
    } else {
        hit.sender.trim()
    };
    let time = super::thread_layout::list_time(hit.sent_at, now);
    if sender.is_empty() {
        format!("{time}  {}", hit.text)
    } else {
        format!("{time}  {sender}: {}", hit.text)
    }
}

fn jump(hit: &ChatFindHit, out: &mut Vec<Intent>) {
    out.push(Intent::OpenFoundMessage {
        protocol: hit.protocol,
        conversation_id: hit.conversation_id.clone(),
        topic: hit.topic,
        message_id: hit.message_id.clone(),
    });
}

/// The keys of the find field in this frame.
struct FieldKeys {
    focused: bool,
    enter: bool,
    shift: bool,
    up: bool,
    down: bool,
}

impl FieldKeys {
    /// Read the keys before the field is drawn, and consume them: a
    /// focused single-line field takes Enter itself and loses the
    /// focus, and the next Enter must still reach this find.
    fn read(ctx: &egui::Context) -> Self {
        let focused = ctx.memory(|memory| memory.has_focus(field_id()));
        let (enter, shift, up, down) = ctx.input_mut(|input| {
            if !focused {
                return (false, false, false, false);
            }
            let shift = input.modifiers.shift;
            let enter = if shift {
                input.consume_key(egui::Modifiers::SHIFT, egui::Key::Enter)
                    || input.consume_key(egui::Modifiers::NONE, egui::Key::Enter)
            } else {
                input.consume_key(egui::Modifiers::NONE, egui::Key::Enter)
            };
            let up = input.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp);
            let down = input.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown);
            (enter, shift && enter, up, down)
        });
        Self {
            focused,
            enter,
            shift,
            up,
            down,
        }
    }

    fn navigated(&self) -> bool {
        self.focused && (self.enter || self.up || self.down)
    }
}

/// Draw the bar under the thread header. Nothing shows when the bar is
/// closed, or in the pane without the focus.
pub(crate) fn bar(
    ui: &mut egui::Ui,
    snapshot: &View<'_>,
    passive: bool,
    out: &mut Vec<Intent>,
) -> bool {
    if passive || !is_open(snapshot) || snapshot.pane.conversation.is_none() {
        return false;
    }
    let ctx = ui.ctx().clone();
    let palette = theme::palette(ui);
    let view = snapshot.chat_find();
    let hits_len = match &view {
        ChatFindView::Found(hits) => hits.len(),
        _ => 0,
    };
    let highlight = if hits_len == 0 {
        0
    } else {
        snapshot.pane.chat_find_highlight.min(hits_len - 1)
    };
    let mut close = false;
    let mut clicked: Option<usize> = None;
    // The keys of the field, read before the field is drawn.
    let field_keys = FieldKeys::read(&ctx);
    egui::Frame::new()
        .inner_margin(egui::Margin::symmetric(INSET as i8, space::S as i8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                let mut text = snapshot.pane.chat_find.clone();
                let output = egui::TextEdit::singleline(&mut text)
                    .id(field_id())
                    .desired_width(FIELD_WIDTH)
                    .hint_text(RichText::new(FIELD_NAME).color(palette.text3))
                    .show(ui);
                super::a11y::name(&ctx, output.response.id, FIELD_NAME);
                let focus = ctx.data(|data| data.get_temp::<bool>(focus_id()).unwrap_or(false));
                if focus {
                    ctx.data_mut(|data| data.remove::<bool>(focus_id()));
                    output.response.request_focus();
                } else if field_keys.navigated() {
                    // Keep the focus for the next press.
                    output.response.request_focus();
                }
                if output.response.changed() {
                    out.push(Intent::SetChatFind(text.into()));
                }
                ui.label(RichText::new(count(&view)).small().color(palette.text2));
                if ui.button("Close").clicked() {
                    close = true;
                }
                // Keys of the field: Enter goes to the next match, and
                // Shift+Enter to the previous one. Up and Down move the
                // highlight only. One press, one action.
                if field_keys.navigated() && hits_len > 0 {
                    let next = if field_keys.up || (field_keys.enter && field_keys.shift) {
                        (highlight + hits_len - 1) % hits_len
                    } else {
                        (highlight + 1) % hits_len
                    };
                    out.push(Intent::SetChatFindHighlight(next));
                    if field_keys.enter {
                        clicked = Some(next);
                    }
                }
            });
            if let ChatFindView::Found(hits) = &view {
                egui::ScrollArea::vertical()
                    .id_salt("chat-find-results")
                    .max_height(LIST_HEIGHT)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        for (index, hit) in hits.iter().enumerate() {
                            let text = line(hit, &snapshot.now());
                            let response = ui
                                .selectable_label(
                                    index == highlight,
                                    RichText::new(text).color(palette.text),
                                )
                                .on_hover_cursor(egui::CursorIcon::PointingHand);
                            if response.clicked() {
                                out.push(Intent::SetChatFindHighlight(index));
                                clicked = Some(index);
                            }
                        }
                    });
            }
        });
    if let ChatFindView::Found(hits) = &view
        && let Some(index) = clicked
        && let Some(hit) = hits.get(index)
    {
        jump(hit, out);
    }
    if close {
        out.push(Intent::SetChatFindOpen(false));
    }
    true
}
