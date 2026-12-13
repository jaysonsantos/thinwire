//! The in-chat find (Ctrl+F, Cmd+F on macOS) of the open thread (#514,
//! #535): a bar under the thread header that finds the text in this chat.
//!
//! The core has the search (`View::chat_find`): an account with
//! `message_search` searches this chat on the server, also older than
//! the loaded pages; the other accounts search their loaded messages.
//! A click on a result, or Enter in the field, opens the chat at the
//! message and loads older pages when the message is not loaded yet.
//!
//! The open state, the text, and the highlight stay in the memory of
//! egui. A text change goes to the core (`Intent::SetChatFind`). No log
//! line has a chat name or the text.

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

/// The bar while it is open.
#[derive(Clone, Default)]
struct State {
    query: String,
    highlight: usize,
    /// Ask for the focus of the field in this frame.
    focus: bool,
}

fn state_id() -> egui::Id {
    egui::Id::unique("thinwire-chat-find")
}

fn field_id() -> egui::Id {
    egui::Id::unique("thinwire-chat-find-field")
}

/// The bar is open.
pub(crate) fn is_open(ctx: &egui::Context) -> bool {
    ctx.data(|data| data.get_temp::<State>(state_id()).is_some())
}

/// Close the bar and clear the text in the core.
fn close(ctx: &egui::Context, out: &mut Vec<Intent>) {
    ctx.data_mut(|data| data.remove::<State>(state_id()));
    out.push(Intent::SetChatFind(String::new().into()));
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
    if is_open(ctx) {
        close(ctx, out);
    } else {
        ctx.data_mut(|data| {
            data.insert_temp(
                state_id(),
                State {
                    focus: true,
                    ..State::default()
                },
            )
        });
    }
}

/// Close the bar, as Esc does. `true` when it was open.
pub(crate) fn take_escape(ctx: &egui::Context, out: &mut Vec<Intent>) -> bool {
    let was_open = is_open(ctx);
    if was_open {
        close(ctx, out);
    }
    was_open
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
fn line(hit: &ChatFindHit, now: thinwire_core::ViewNow) -> String {
    let sender = if hit.outbound {
        "You"
    } else {
        hit.sender.trim()
    };
    let time = super::ui::view_list_time(hit.sent_at, now);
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
    fn read(ctx: &egui::Context) -> Self {
        let focused = ctx.memory(|memory| memory.has_focus(field_id()));
        let (enter, shift, up, down) = ctx.input(|input| {
            (
                input.key_pressed(egui::Key::Enter),
                input.modifiers.shift,
                input.key_pressed(egui::Key::ArrowUp),
                input.key_pressed(egui::Key::ArrowDown),
            )
        });
        Self {
            focused,
            enter,
            shift,
            up,
            down,
        }
    }
}
/// Draw the bar under the thread header. Nothing shows when the bar is
/// closed, or in the pane without the focus. `true` when it drew: the
/// caller then knows the field owns Enter.
pub(crate) fn bar(
    ui: &mut egui::Ui,
    snapshot: &View<'_>,
    passive: bool,
    out: &mut Vec<Intent>,
) -> bool {
    if passive || snapshot.pane.conversation.is_none() {
        return false;
    }
    let ctx = ui.ctx().clone();
    let Some(mut state) = ctx.data(|data| data.get_temp::<State>(state_id())) else {
        return false;
    };
    let palette = theme::palette(ui);
    let view = snapshot.chat_find();
    let hits_len = match &view {
        ChatFindView::Found(hits) => hits.len(),
        _ => 0,
    };
    if state.highlight >= hits_len && hits_len > 0 {
        state.highlight = hits_len - 1;
    }
    let mut closed = false;
    let mut clicked: Option<usize> = None;
    // The keys of the field, read before the field is drawn: a focused
    // single-line field takes Enter itself.
    let field_keys = FieldKeys::read(&ctx);
    egui::Frame::new()
        .inner_margin(egui::Margin::symmetric(INSET as i8, space::S as i8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                let mut text = state.query.clone();
                let output = egui::TextEdit::singleline(&mut text)
                    .id(field_id())
                    .desired_width(FIELD_WIDTH)
                    .hint_text(RichText::new(FIELD_NAME).color(palette.text3))
                    .show(ui);
                super::a11y::name(&ctx, output.response.id, FIELD_NAME);
                if state.focus {
                    output.response.request_focus();
                    state.focus = false;
                }
                if output.response.changed() {
                    state.query = text;
                    state.highlight = 0;
                    out.push(Intent::SetChatFind(state.query.clone().into()));
                }
                ui.label(RichText::new(count(&view)).small().color(palette.text2));
                if ui.button("Close").clicked() {
                    closed = true;
                }
                // Keys of the field: Enter goes to the next match, and
                // Shift+Enter to the previous one. Up and Down move the
                // highlight only. Read before the field, so the field
                // cannot take Enter first. One press, one action.
                if field_keys.focused {
                    if hits_len > 0 && field_keys.enter {
                        let next = if field_keys.shift {
                            (state.highlight + hits_len - 1) % hits_len
                        } else {
                            (state.highlight + 1) % hits_len
                        };
                        state.highlight = next;
                        clicked = Some(next);
                    } else if hits_len > 0 && (field_keys.up || field_keys.down) {
                        let next = if field_keys.up {
                            (state.highlight + hits_len - 1) % hits_len
                        } else {
                            (state.highlight + 1) % hits_len
                        };
                        state.highlight = next;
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
                            let text = line(hit, snapshot.now());
                            let selected = index == state.highlight;
                            let response = ui
                                .selectable_label(selected, RichText::new(text).color(palette.text))
                                .on_hover_cursor(egui::CursorIcon::PointingHand);
                            if response.clicked() {
                                state.highlight = index;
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
    if closed {
        close(&ctx, out);
    } else {
        ctx.data_mut(|data| data.insert_temp(state_id(), state));
    }
    true
}
