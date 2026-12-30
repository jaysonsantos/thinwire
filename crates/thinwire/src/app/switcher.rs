//! The chat switcher (Cmd-K, Ctrl-K on Linux and Windows): a box over the
//! window that finds a chat of any account by its name and opens it.
//!
//! One list for every account, with no switch between "this account" and
//! "all accounts": the user often does not remember which app a person
//! writes in. A chat of the account of the pane goes first among the
//! chats that match equally well, and each row names its account.
//!
//! With no text, the box shows the chats that the user opened last in this
//! run ("Recent"), then the other chats, newest first. The recent list is
//! in the memory of the window only. It is not saved.
//!
//! The text, the highlight, and the recent list stay in the memory of
//! egui. No log line has a chat name or the text.

use eframe::egui::{self, RichText};
use thinwire_core::{Intent, View};
use thinwire_protocol::{Conversation, ProtocolId};

use super::theme::{self, space};

/// The width of the box.
const WIDTH: f32 = 420.0;
/// The tallest list before it scrolls.
const LIST_HEIGHT: f32 = 380.0;
/// The height of one row.
const ROW_HEIGHT: f32 = 48.0;
/// The side of the picture of a chat.
const PICTURE_SIDE: f32 = 34.0;
/// The most recent chats with no text.
const RECENT_ROWS: usize = 6;
/// The most rows in the list.
const MAX_ROWS: usize = 60;
/// The most chats that the recent list keeps.
const RECENT_KEEP: usize = 20;

/// The AccessKit name of the search field.
pub(crate) const FIELD_NAME: &str = "Switch to chat";

fn state_id() -> egui::Id {
    egui::Id::unique("thinwire-switcher")
}

fn recent_id() -> egui::Id {
    egui::Id::unique("thinwire-switcher-recent")
}

/// The box while it is open.
#[derive(Clone, Default)]
struct Open {
    query: String,
    highlight: usize,
    /// The highlight moved by a key in this frame: scroll it into view.
    moved: bool,
}

type Recent = Vec<(ProtocolId, String)>;

/// The box is open.
pub(crate) fn is_open(ctx: &egui::Context) -> bool {
    ctx.data(|data| data.get_temp::<Open>(state_id()).is_some())
}

/// Open the box with an empty text.
pub(crate) fn open(ctx: &egui::Context) {
    ctx.data_mut(|data| data.insert_temp(state_id(), Open::default()));
}

fn close(ctx: &egui::Context) {
    ctx.data_mut(|data| data.remove::<Open>(state_id()));
}

/// Cmd-K (Ctrl-K) opens the box, and a second press closes it. Call it
/// before a text field reads the keys of the frame.
pub(crate) fn shortcut(ctx: &egui::Context) {
    let pressed = ctx.input_mut(|input| input.consume_key(egui::Modifiers::COMMAND, egui::Key::K));
    if pressed {
        if is_open(ctx) {
            close(ctx);
        } else {
            open(ctx);
        }
    }
}

/// Close the box, as Esc does. `true` when it was open.
pub(crate) fn take_escape(ctx: &egui::Context) -> bool {
    let was_open = is_open(ctx);
    close(ctx);
    was_open
}

/// Keep the open chat first in the recent list. Call it each frame.
pub(crate) fn note_open_chat(ctx: &egui::Context, snapshot: &View<'_>) {
    let Some(id) = snapshot.pane.conversation.as_deref() else {
        return;
    };
    let protocol = snapshot.pane.protocol;
    ctx.data_mut(|data| {
        let recent = data.get_temp_mut_or_default::<Recent>(recent_id());
        if recent
            .first()
            .is_some_and(|(account, chat)| *account == protocol && chat == id)
        {
            return;
        }
        recent.retain(|(account, chat)| !(*account == protocol && chat == id));
        recent.insert(0, (protocol, id.to_owned()));
        recent.truncate(RECENT_KEEP);
    });
}

/// A section of the list.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Section {
    Recent,
    Chats,
}

impl Section {
    const fn title(self) -> &'static str {
        match self {
            Self::Recent => "RECENT",
            Self::Chats => "CHATS",
        }
    }
}

/// Lower case, with no accent on the common Latin letters, so "familia"
/// finds "Família".
fn fold(text: &str) -> String {
    text.chars()
        .flat_map(char::to_lowercase)
        .map(|ch| match ch {
            'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' => 'a',
            'ç' => 'c',
            'è' | 'é' | 'ê' | 'ë' => 'e',
            'ì' | 'í' | 'î' | 'ï' => 'i',
            'ñ' => 'n',
            'ò' | 'ó' | 'ô' | 'õ' | 'ö' => 'o',
            'ù' | 'ú' | 'û' | 'ü' => 'u',
            'ý' | 'ÿ' => 'y',
            other => other,
        })
        .collect()
}

/// How well `title` matches `query` (both folded): 0 at the start of the
/// name, 1 at the start of a word, 2 inside a word. `None`: no match.
fn match_class(title: &str, query: &str) -> Option<u8> {
    let at = title.find(query)?;
    if at == 0 {
        return Some(0);
    }
    let word_start = title.match_indices(query).any(|(index, _)| {
        title[..index]
            .chars()
            .next_back()
            .is_some_and(|before| !before.is_alphanumeric())
    });
    Some(if word_start { 1 } else { 2 })
}

/// The rows of the list, in order. `chats` is newest first. `current` is
/// the account of the pane, and `open` the open chat.
pub(crate) fn rows<'a>(
    chats: &[&'a Conversation],
    query: &str,
    recent: &[(ProtocolId, String)],
    current: ProtocolId,
    open: Option<&str>,
) -> Vec<(Section, &'a Conversation)> {
    let query = fold(query.trim());
    let is_open = |row: &Conversation| row.protocol == current && open == Some(row.id.as_str());
    if query.is_empty() {
        let mut list: Vec<(Section, &Conversation)> = recent
            .iter()
            .filter_map(|(account, id)| {
                chats
                    .iter()
                    .find(|row| row.protocol == *account && row.id == *id)
                    .copied()
            })
            .filter(|row| !is_open(row))
            .take(RECENT_ROWS)
            .map(|row| (Section::Recent, row))
            .collect();
        let rest: Vec<&Conversation> = chats
            .iter()
            .copied()
            .filter(|row| !is_open(row))
            .filter(|row| {
                !list
                    .iter()
                    .any(|(_, shown)| shown.protocol == row.protocol && shown.id == row.id)
            })
            .collect();
        list.extend(rest.into_iter().map(|row| (Section::Chats, row)));
        list.truncate(MAX_ROWS);
        return list;
    }
    let mut found: Vec<(u8, bool, usize, &Conversation)> = chats
        .iter()
        .enumerate()
        .filter_map(|(order, row)| {
            let class = match_class(&fold(&row.title), &query)?;
            Some((class, row.protocol != current, order, *row))
        })
        .collect();
    // Better match first, then the account of the pane, then the newest.
    found.sort_by_key(|(class, other, order, _)| (*class, *other, *order));
    found
        .into_iter()
        .take(MAX_ROWS)
        .map(|(_, _, _, row)| (Section::Chats, row))
        .collect()
}

/// The box over the window, while it is open. A click on a row, or Enter
/// on the highlighted row, opens that chat.
pub(crate) fn dialog(ctx: &egui::Context, snapshot: &View<'_>, out: &mut Vec<Intent>) {
    let Some(mut state) = ctx.data(|data| data.get_temp::<Open>(state_id())) else {
        return;
    };
    let recent = ctx
        .data(|data| data.get_temp::<Recent>(recent_id()))
        .unwrap_or_default();
    let chats = snapshot.switcher_chats();
    let list = rows(
        &chats,
        &state.query,
        &recent,
        snapshot.pane.protocol,
        snapshot.pane.conversation.as_deref(),
    );
    // Keys first, before the text field reads them.
    let (down, up, enter) = ctx.input_mut(|input| {
        let tab_back = input.consume_key(egui::Modifiers::SHIFT, egui::Key::Tab);
        let down = input.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown)
            || input.consume_key(egui::Modifiers::NONE, egui::Key::Tab);
        let up = input.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp) || tab_back;
        let enter = input.consume_key(egui::Modifiers::NONE, egui::Key::Enter);
        (down, up, enter)
    });
    state.moved = false;
    if !list.is_empty() {
        if down {
            state.highlight = (state.highlight + 1) % list.len();
            state.moved = true;
        }
        if up {
            state.highlight = (state.highlight + list.len() - 1) % list.len();
            state.moved = true;
        }
    }
    state.highlight = state.highlight.min(list.len().saturating_sub(1));
    let mut picked = None;
    if enter && let Some((_, row)) = list.get(state.highlight) {
        picked = Some(*row);
    }
    let accounts = {
        let mut seen: Vec<ProtocolId> = chats.iter().map(|row| row.protocol).collect();
        seen.dedup();
        seen.sort_by_key(|id| id.key());
        seen.dedup();
        seen.len()
    };
    let mut query_changed = false;
    let modal = super::theme::dialog(ctx, state_id().with("modal")).show(ctx, |ui| {
        ui.set_width(WIDTH);
        let palette = theme::palette(ui);
        let field = ui.add(
            egui::TextEdit::singleline(&mut state.query)
                .id(state_id().with("field"))
                .hint_text("Search chats in every account")
                .desired_width(f32::INFINITY),
        );
        super::a11y::name(ui.ctx(), field.id, FIELD_NAME);
        if !field.has_focus() {
            field.request_focus();
        }
        query_changed = field.changed();
        ui.add_space(space::S);
        egui::ScrollArea::vertical()
            .id_salt("switcher-chats")
            .max_height(LIST_HEIGHT)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                if list.is_empty() {
                    ui.label(RichText::new("No chat matches.").color(palette.text2));
                }
                let mut section = None;
                for (index, (row_section, row)) in list.iter().enumerate() {
                    if section != Some(*row_section) {
                        section = Some(*row_section);
                        if !state.query.trim().is_empty() {
                            // A search has one list, with no section title.
                        } else {
                            ui.add_space(space::XS);
                            ui.label(
                                RichText::new(row_section.title())
                                    .small()
                                    .family(theme::semibold())
                                    .color(palette.text3),
                            );
                        }
                    }
                    let lit = index == state.highlight;
                    let response = row_ui(ui, row, lit, accounts > 1, out);
                    if lit && state.moved {
                        response.scroll_to_me(None);
                    }
                    if response.clicked() {
                        picked = Some(*row);
                    }
                }
            });
        ui.add_space(space::S);
        ui.label(
            RichText::new("Up and Down to move, Enter to open, Esc to close")
                .small()
                .color(palette.text3),
        );
    });
    if query_changed {
        state.highlight = 0;
    }
    if let Some(row) = picked {
        out.push(Intent::JumpToChat {
            protocol: row.protocol,
            conversation_id: row.id.clone(),
        });
        close(ctx);
        return;
    }
    if modal.should_close() {
        close(ctx);
        return;
    }
    ctx.data_mut(|data| data.insert_temp(state_id(), state));
}

/// One row: the picture of the chat with the tile of its protocol, the
/// name, the account, and the unread count.
fn row_ui(
    ui: &mut egui::Ui,
    row: &Conversation,
    lit: bool,
    name_account: bool,
    out: &mut Vec<Intent>,
) -> egui::Response {
    let palette = theme::palette(ui);
    let width = ui.available_width();
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(width, ROW_HEIGHT), egui::Sense::click());
    let account = row.protocol.label();
    response.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::Role::Button,
            true,
            format!("Open {}, {account}", row.title),
        )
    });
    let response = response.on_hover_cursor(egui::CursorIcon::PointingHand);
    let fill = if lit || response.hovered() {
        palette.hover
    } else {
        ui.visuals().window_fill
    };
    if fill != ui.visuals().window_fill {
        ui.painter()
            .rect_filled(rect, egui::CornerRadius::same(theme::radius::ROW), fill);
    }
    let picture = egui::Rect::from_center_size(
        egui::pos2(rect.left() + space::S + PICTURE_SIDE * 0.5, rect.center().y),
        egui::vec2(PICTURE_SIDE, PICTURE_SIDE),
    );
    super::photos::paint_avatar(
        ui,
        picture,
        row.protocol,
        &row.id,
        &row.title,
        &row.avatar,
        fill,
        out,
    );
    let mut right = rect.right() - space::S;
    if row.unread > 0 {
        let text = if row.unread > 99 {
            "99+".to_owned()
        } else {
            row.unread.to_string()
        };
        let font = egui::FontId::new(theme::size::CAPTION, theme::semibold());
        let galley = ui.painter().layout_no_wrap(text, font, palette.on_badge);
        let pill = egui::Rect::from_min_size(
            egui::pos2(
                right - (galley.size().x + space::S).max(20.0),
                rect.center().y - (galley.size().y + space::XS) * 0.5,
            ),
            egui::vec2(
                (galley.size().x + space::S).max(20.0),
                galley.size().y + space::XS,
            ),
        );
        ui.painter().rect_filled(
            pill,
            egui::CornerRadius::same(theme::radius::PILL),
            palette.badge,
        );
        ui.painter().galley(
            pill.center() - galley.size() * 0.5,
            galley,
            palette.on_badge,
        );
        right = pill.left() - space::S;
    }
    let left = picture.right() + space::M;
    let line = |text: &str, font: egui::FontId, color: egui::Color32| {
        let mut job = egui::text::LayoutJob::simple_singleline(text.to_owned(), font, color);
        job.wrap = egui::text::TextWrapping::truncate_at_width((right - left).max(0.0));
        ui.painter().layout_job(job)
    };
    let title = line(
        &row.title,
        egui::TextStyle::Body.resolve(ui.style()),
        palette.text,
    );
    if name_account {
        let under = line(
            &account,
            egui::FontId::new(theme::size::CAPTION, egui::FontFamily::Proportional),
            palette.text2,
        );
        let top = rect.center().y - (title.size().y + under.size().y) * 0.5;
        let under_top = top + title.size().y;
        ui.painter()
            .galley(egui::pos2(left, top), title, palette.text);
        ui.painter()
            .galley(egui::pos2(left, under_top), under, palette.text2);
    } else {
        let top = rect.center().y - title.size().y * 0.5;
        ui.painter()
            .galley(egui::pos2(left, top), title, palette.text);
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chat(protocol: ProtocolId, id: &str, title: &str) -> Conversation {
        Conversation {
            protocol,
            id: id.into(),
            title: title.into(),
            participant: title.into(),
            preview: String::new(),
            unread: 0,
            order: 0,
            last_at: 0,
            is_group: false,
            writable: true,
            placeholder: false,
            muted: false,
            has_topics: false,
            avatar: Default::default(),
            mentions_notify: false,
        }
    }

    fn titles(list: &[(Section, &Conversation)]) -> Vec<String> {
        list.iter().map(|(_, row)| row.title.clone()).collect()
    }

    #[test]
    fn a_search_ranks_the_start_of_a_name_and_the_account_of_the_pane_first() {
        let chats = [
            chat(ProtocolId::WhatsApp, "w1", "Família PSR"),
            chat(ProtocolId::Signal, "s1", "Ana Bibi"),
            chat(ProtocolId::Telegram, "t1", "Bibi Paulino"),
            chat(ProtocolId::WhatsApp, "w2", "Bibi Paulino"),
            chat(ProtocolId::Telegram, "t2", "Rabibi"),
        ];
        let refs: Vec<&Conversation> = chats.iter().collect();
        let list = rows(&refs, "bibi", &[], ProtocolId::WhatsApp, None);
        let found: Vec<(ProtocolId, &str)> = list
            .iter()
            .map(|(_, row)| (row.protocol, row.id.as_str()))
            .collect();
        assert_eq!(
            found,
            [
                (ProtocolId::WhatsApp, "w2"),
                (ProtocolId::Telegram, "t1"),
                (ProtocolId::Signal, "s1"),
                (ProtocolId::Telegram, "t2"),
            ]
        );
        assert_eq!(
            titles(&rows(&refs, "FAMILIA", &[], ProtocolId::Telegram, None)),
            ["Família PSR"],
            "case and accents do not count"
        );
        assert!(rows(&refs, "zzz", &[], ProtocolId::Telegram, None).is_empty());
    }

    #[test]
    fn with_no_text_the_recent_chats_come_first_and_the_open_chat_is_left_out() {
        let chats = [
            chat(ProtocolId::Telegram, "t1", "Newest"),
            chat(ProtocolId::WhatsApp, "w1", "Older"),
            chat(ProtocolId::Signal, "s1", "Oldest"),
        ];
        let refs: Vec<&Conversation> = chats.iter().collect();
        let recent = vec![
            (ProtocolId::Telegram, "t1".to_owned()),
            (ProtocolId::Signal, "s1".to_owned()),
            (ProtocolId::Discord, "gone".to_owned()),
        ];
        let list = rows(&refs, "", &recent, ProtocolId::Telegram, Some("t1"));
        assert_eq!(
            list.iter()
                .map(|(section, row)| (*section, row.title.as_str()))
                .collect::<Vec<_>>(),
            [(Section::Recent, "Oldest"), (Section::Chats, "Older")]
        );
    }
}
