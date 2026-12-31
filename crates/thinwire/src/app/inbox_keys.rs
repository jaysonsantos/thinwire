//! Inbox keyboard and AccessKit. A click on the preview opens that chat.

use egui_kittest::Harness;
use egui_kittest::kittest::{By, NodeT, Queryable};
use thinwire_core::state::Snapshot;
use thinwire_core::state::test_support::{
    ready_with_chats, show_only, show_protocol, telegram_chat,
};
use thinwire_core::{Intent, View};
use thinwire_protocol::{
    AccountState, AdapterEvent, ChatMessage, Delivery, HelperFault, HelperState, MessageLink,
    OutgoingUpdate, ProtocolId, outgoing_delivery,
};

use super::theme;
use super::ui::{self, Hints};
use thinwire_core::secrets::SecretStore;
use thinwire_core::settings::Settings;

struct InboxUi {
    snapshot: Snapshot,
    store: SecretStore,
    settings: Settings,
    hints: Hints,
    /// When set, a thread Retry control takes keyboard focus.
    focus_retry: bool,
    selects: u32,
    /// How many times the compose field asked for a send.
    sends: u32,
    /// Copy one-shot hints from the snapshot each frame, as the app does.
    apply_hints: bool,
    /// Protocols whose Restart the user clicked (#246).
    restarts: Vec<ProtocolId>,
    /// The account intents of the clicks (ADR 0014).
    account_intents: Vec<Intent>,
    /// The intents of the message menu.
    message_intents: Vec<Intent>,
    /// Reply-quote targets that the thread scrolled to, as the app takes them.
    scrolled_to: Vec<String>,
}

impl InboxUi {
    fn ready() -> Self {
        let store = SecretStore::memory();
        let mut snapshot = ready_with_chats(&store);
        // These tests are about the Telegram inbox. The account rows of the
        // other protocols change the layout, so hide them in every build.
        show_only(&mut snapshot, &[ProtocolId::Telegram]);
        for (id, title, order, preview) in [
            (1, "Ada", 10, "seen from Ada"),
            (2, "Bob", 5, "seen from Bob"),
        ] {
            let mut conversation = telegram_chat(id, title, order);
            conversation.preview = preview.into();
            snapshot.apply(AdapterEvent::ConversationUpsert { conversation });
        }
        for name in ["Ada", "Bob", "Bibi", "Nora"] {
            snapshot.apply(AdapterEvent::User {
                protocol: ProtocolId::Telegram,
                user: thinwire_protocol::User::named(thinwire_protocol::UserId::new(name), name),
            });
        }
        snapshot.apply(AdapterEvent::ChatListLoaded {
            protocol: thinwire_protocol::ProtocolId::Telegram,
        });
        snapshot.apply(AdapterEvent::HistoryLoaded {
            protocol: thinwire_protocol::ProtocolId::Telegram,
            conversation_id: "telegram:1".into(),
            store_cursor: None,
        });
        snapshot.take_commands();
        let settings = Settings::load_from(std::env::temp_dir().join("thinwire-inbox-keys-test"));
        Self {
            snapshot,
            store,
            settings,
            hints: Hints::default(),
            focus_retry: false,
            selects: 0,
            sends: 0,
            apply_hints: false,
            restarts: Vec::new(),
            account_intents: Vec::new(),
            message_intents: Vec::new(),
            scrolled_to: Vec::new(),
        }
    }

    /// The inbox with a WhatsApp account row whose helper has this state.
    fn with_whatsapp_helper(helper: HelperState) -> Self {
        let mut state = Self::ready();
        show_protocol(&mut state.snapshot, ProtocolId::WhatsApp);
        state.snapshot.apply(AdapterEvent::Helper {
            protocol: ProtocolId::WhatsApp,
            state: helper,
        });
        state
    }
}

fn draw(ui: &mut egui::Ui, state: &mut InboxUi) {
    // The harness runs one frame before the test can install fonts. That frame
    // still has the default style, so it only installs and returns.
    theme::install(ui.ctx());
    if !ui.style().text_styles.contains_key(&theme::row_title()) {
        return;
    }
    let mut out = Vec::new();
    {
        let view = View::from_parts(&state.snapshot, &state.store, &state.settings);
        if state.apply_hints {
            state.hints = Hints::from_view(&view);
        }
        let mut player = super::audio::Player::new();
        ui::draw(ui, &view, &mut state.hints, &mut player, &mut out);
    }
    if state.apply_hints
        && state.hints.used_scroll_to_message()
        && let Some(id) = state.snapshot.take_scroll_to_message()
    {
        state.scrolled_to.push(id);
    }
    for intent in out {
        match intent {
            Intent::SelectConversation { id } => {
                state.selects += 1;
                state.snapshot.select_conversation(id);
            }
            Intent::SendDraft { .. } => state.sends += 1,
            Intent::RestartHelper(protocol) => state.restarts.push(protocol),
            Intent::Key(key) if state.snapshot.adding_account() => {
                state.snapshot.center_key(key, &state.store);
            }
            Intent::OpenAddAccount => state.snapshot.open_add_list(),
            Intent::CloseAddAccount => state.snapshot.close_add_list(),
            intent @ (Intent::AddAccount(_)
            | Intent::LinkAccount(_)
            | Intent::RemoveAccount(_)
            | Intent::UnlinkAccount(_)
            | Intent::Slack(_)) => state.account_intents.push(intent),
            Intent::ReplyTo {
                protocol,
                conversation_id,
                message_id,
            } => {
                state
                    .snapshot
                    .begin_reply(protocol, &conversation_id, &message_id);
                state.message_intents.push(Intent::ReplyTo {
                    protocol,
                    conversation_id,
                    message_id,
                });
            }
            intent @ (Intent::React { .. }
            | Intent::DeleteMessage { .. }
            | Intent::EditMessage { .. }
            | Intent::CancelEdit
            | Intent::CancelReply) => state.message_intents.push(intent),
            Intent::SelectProtocol(protocol) => state.snapshot.select_protocol(protocol),
            Intent::SelectAll => state.snapshot.select_all(),
            Intent::SelectMessage {
                protocol,
                conversation_id,
                message_id,
            } => state
                .snapshot
                .toggle_selection(protocol, &conversation_id, &message_id),
            Intent::ClearSelection => state.snapshot.clear_selection(),
            Intent::JumpToChat {
                protocol,
                conversation_id,
            } => state.snapshot.jump_to_chat(protocol, conversation_id),
            Intent::JumpToMessage { message_id, .. } => {
                state.snapshot.jump_to_message(&message_id);
            }
            Intent::OpenFoundMessage {
                protocol,
                conversation_id,
                topic,
                message_id,
            } => state
                .snapshot
                .open_found_message(protocol, &conversation_id, topic, &message_id),
            Intent::OpenForward {
                protocol,
                conversation_id,
                message_id,
            } => state
                .snapshot
                .open_forward(protocol, &conversation_id, message_id.as_deref()),
            Intent::SetForwardQuery(query) => state.snapshot.set_forward_query(query.into_inner()),
            Intent::SetChatFind(text) => state.snapshot.set_chat_find(text.into_inner()),
            Intent::SetChatFindOpen(open) => state.snapshot.set_chat_find_open(open),
            Intent::SetChatFindHighlight(highlight) => {
                state.snapshot.set_chat_find_highlight(highlight)
            }
            Intent::ForwardTo { conversation_id } => state.snapshot.forward_to(&conversation_id),
            Intent::CancelForward => state.snapshot.cancel_forward(),
            Intent::ForwardToTopic { topic } => {
                state
                    .snapshot
                    .forward_to_topic(thinwire_protocol::ForwardTopic::Topic(topic));
            }
            Intent::ForwardToNewTopic { name } => {
                state
                    .snapshot
                    .forward_to_topic(thinwire_protocol::ForwardTopic::New(name.into_inner()));
            }
            Intent::ForwardBack => state.snapshot.forward_back(),
            Intent::SetRailCollapsed(collapsed) => state.settings.set_rail_collapsed(collapsed),
            Intent::SetSendTyping(on) => state.settings.set_send_typing(on),
            Intent::SetUnreadBadge(on) => state.settings.set_unread_badge(on),
            Intent::SetLocalControl(on) => state.settings.set_local_control(on),
            Intent::SetLocalControlUi(on) => state.settings.set_local_control_ui(on),
            Intent::SetLocalControlSend(on) => state.settings.set_local_control_send(on),
            Intent::SetPersonColors(on) => state.settings.set_person_colors(on),
            Intent::SetLinkPreviews(on) => state.settings.set_link_previews(on),
            Intent::SetMediaDownload(value) => state.settings.set_media_download(value),
            Intent::UseEmoji(emoji) => state.settings.use_emoji(&emoji),
            Intent::MoveAccount { account, up } => {
                if state.snapshot.move_account(account, up) {
                    state
                        .settings
                        .set_account_order(state.snapshot.account_order());
                }
            }
            Intent::AddAttachments {
                protocol,
                conversation_id,
                topic,
                paths,
            } => state
                .snapshot
                .add_attachments(protocol, &conversation_id, topic, paths),
            Intent::RemoveAttachment {
                protocol,
                conversation_id,
                topic,
                index,
            } => state
                .snapshot
                .remove_attachment(protocol, &conversation_id, topic, index),
            Intent::CloseTopic { conversation_id } => {
                if state.snapshot.pane.conversation.as_deref() == Some(conversation_id.as_str()) {
                    state.snapshot.close_open_topic();
                }
            }
            Intent::ShowNotice(protocol) => state.snapshot.open_notice_review(protocol),
            Intent::CloseNotice => state.snapshot.close_notice_review(),
            Intent::Retry { message_id } => state.snapshot.retry_send(&message_id),
            Intent::MoveInbox { delta } => state.snapshot.move_inbox_selection(delta),
            Intent::FocusInbox { id } => state.snapshot.focus_inbox_row(id),
            Intent::SetSearch(text) => state.snapshot.set_search(text.into_inner()),
            Intent::SetDraft {
                protocol,
                conversation_id,
                topic,
                text,
            } => state
                .snapshot
                .set_draft(protocol, &conversation_id, topic, text.into_inner()),
            Intent::MarkChatRead {
                protocol,
                conversation_id,
            } => state.snapshot.mark_chat_read(protocol, &conversation_id),
            Intent::PressButton {
                protocol,
                conversation_id,
                message_id,
                data,
            } => state
                .snapshot
                .press_button(protocol, &conversation_id, &message_id, data),
            Intent::SendKeyboardText {
                protocol,
                conversation_id,
                text,
            } => state
                .snapshot
                .send_keyboard_text(protocol, &conversation_id, &text),
            Intent::CloseButtonNotice => state.snapshot.close_button_notice(),
            Intent::SeenNewest => state.snapshot.see_newest(),
            Intent::SetNotifyLevel {
                protocol,
                conversation_id,
                level,
            } => {
                state
                    .settings
                    .set_notify_level(protocol, &conversation_id, level);
            }
            _ => {}
        }
    }
    if state.focus_retry {
        ui.interact(
            egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(8.0, 8.0)),
            egui::Id::unique("thread-retry"),
            egui::Sense::click(),
        )
        .request_focus();
    }
}

fn harness(state: InboxUi) -> Harness<'static, InboxUi> {
    let harness = Harness::builder()
        .with_size(egui::vec2(960.0, 720.0))
        .build_ui_state(draw, state);
    theme::install(&harness.ctx);
    harness
}

/// #246 UX: when the helper stopped for good, the WhatsApp account row
/// reads "Helper stopped." and has Restart. A click asks the core once.
#[test]
fn a_stopped_helper_row_reads_helper_stopped_with_restart() {
    let mut harness = harness(InboxUi::with_whatsapp_helper(HelperState::Stopped(
        HelperFault::Crashed,
    )));
    harness.run();
    harness.get_by_label("Helper stopped.");
    harness
        .get_by_role_and_label(egui::accesskit::Role::Button, "Restart")
        .click();
    harness.run();
    assert_eq!(harness.state().restarts, [ProtocolId::WhatsApp]);
}

/// #246 UX: a slow helper shows a busy row. The window stays in use: the
/// Telegram inbox next to it still draws.
#[test]
fn a_busy_helper_row_reads_busy_and_has_no_restart() {
    let mut harness = harness(InboxUi::with_whatsapp_helper(HelperState::Busy));
    harness.run();
    harness.get_by_label("Helper is busy…");
    assert!(harness.query_by_label("Restart").is_none());
    assert!(
        harness.query_all_by_label_contains("Ada").next().is_some(),
        "the Telegram inbox still draws"
    );
}

/// Give the ready inbox a linked account of `protocol` with no helper
/// program.
fn linked_with_no_helper(protocol: ProtocolId) -> InboxUi {
    let mut state = InboxUi::ready();
    show_protocol(&mut state.snapshot, protocol);
    state.snapshot.apply(AdapterEvent::Account {
        protocol,
        state: thinwire_protocol::AccountState::Linked,
    });
    state.snapshot.apply(AdapterEvent::Helper {
        protocol,
        state: HelperState::Missing,
    });
    state
}

/// ADR 0013 decision 6: with no helper program a linked account keeps its
/// row and shows "WhatsApp helper missing. Reinstall thinwire."
#[test]
fn a_missing_helper_row_says_reinstall() {
    let mut harness = harness(linked_with_no_helper(ProtocolId::WhatsApp));
    harness.run();
    harness.get_by_label("Helper missing");
    harness.get_by_label("WhatsApp helper missing. Reinstall thinwire.");
    assert!(harness.query_by_label("Restart").is_none());
}

/// #248 UX: the Signal helper stopped for good, and the WhatsApp helper
/// runs. Only the Signal row reads "Helper stopped." and has Restart. A
/// click asks the core to start the Signal helper, not the WhatsApp one.
#[test]
fn a_stopped_signal_helper_row_has_restart_and_the_whatsapp_row_does_not() {
    let mut state = InboxUi::with_whatsapp_helper(HelperState::Running);
    show_protocol(&mut state.snapshot, ProtocolId::Signal);
    state.snapshot.apply(AdapterEvent::Helper {
        protocol: ProtocolId::Signal,
        state: HelperState::Stopped(HelperFault::Crashed),
    });
    let mut harness = harness(state);
    harness.run();
    // One row only: `get_by_label` fails on two matches.
    harness.get_by_label("Helper stopped.");
    harness
        .get_by_role_and_label(egui::accesskit::Role::Button, "Restart")
        .click();
    harness.run();
    assert_eq!(harness.state().restarts, [ProtocolId::Signal]);
}

/// A service that the user never added has no row and no tile. Its entry
/// is in Add account, and Back there shows the inbox again.
#[test]
fn a_service_that_is_not_added_is_only_in_add_account() {
    for collapsed in [false, true] {
        let mut state = InboxUi::ready();
        show_protocol(&mut state.snapshot, ProtocolId::Discord);
        state.settings.set_rail_collapsed(collapsed);
        let mut harness = harness(state);
        harness.run();
        assert!(harness.query_by_label("Discord").is_none(), "{collapsed}");
        harness.get_by_label("Add account").click();
        harness.run();
        harness.get_by_label("Add an account");
        harness.get_by_label_contains("Discord.");
        assert!(
            harness.query_by_label("Add account").is_none(),
            "no sidebar"
        );
        harness.get_by_label("Back").click();
        harness.run();
        harness.get_by_label("Add account");

        harness
            .state_mut()
            .snapshot
            .select_protocol(ProtocolId::Discord);
        harness.run();
        assert!(
            harness.query_all_by_label("Discord").next().is_some(),
            "{collapsed}: the open account has a row"
        );
    }
}

/// ADR 0013 decision 6 for Signal: with no helper program a linked account
/// keeps its row and shows "Signal helper missing. Reinstall thinwire."
#[test]
fn a_missing_signal_helper_row_says_reinstall() {
    let mut harness = harness(linked_with_no_helper(ProtocolId::Signal));
    harness.run();
    harness.get_by_label("Helper missing");
    harness.get_by_label("Signal helper missing. Reinstall thinwire.");
    assert!(harness.query_by_label("Restart").is_none());
}

/// The chat list is the middle column of the selected account. It is to the
/// right of the account rail, and it is not stacked under that rail.
#[test]
fn the_chat_list_sits_beside_the_account_rail() {
    let mut harness = harness(InboxUi::ready());
    harness.run();
    let account = harness
        .query_all(
            By::new()
                .role(egui::accesskit::Role::Button)
                .label("Telegram"),
        )
        .map(|node| node.rect())
        .min_by(|a, b| a.left().total_cmp(&b.left()))
        .expect("account rail");
    let chat = harness
        .get_by_role_and_label(egui::accesskit::Role::Button, "Ada")
        .rect();
    assert!(
        chat.left() >= account.right() - 1.0,
        "chat {:?} account {:?}",
        chat,
        account
    );
    assert!(
        chat.top() < account.bottom(),
        "the chat list is under the account list: chat {:?} account {:?}",
        chat,
        account
    );
}

/// A linked unofficial account shows Unofficial. A click opens the README text
/// and does not start a link.
#[test]
fn unofficial_opens_the_notice() {
    let mut state = InboxUi::ready();
    show_protocol(&mut state.snapshot, ProtocolId::WhatsApp);
    state.snapshot.apply(AdapterEvent::Account {
        protocol: ProtocolId::WhatsApp,
        state: AccountState::Linked,
    });
    let mut harness = harness(state);
    harness.run();
    harness
        .get_by_role_and_label(egui::accesskit::Role::Button, "Unofficial")
        .click();
    harness.run();
    assert_eq!(
        harness.state().snapshot.notice_review(),
        Some(ProtocolId::WhatsApp)
    );
    harness.get_by_label(thinwire_protocol::CRITIC_BULLET_1);
    harness
        .get_by_role_and_label(egui::accesskit::Role::Button, "Close")
        .click();
    harness.run();
    assert!(harness.state().snapshot.notice_review().is_none());
}

/// A pointer click on the name or the status text of an account row selects
/// that account. Before, only the tile took the click: the labels were
/// selectable and kept it.
#[test]
fn a_click_on_the_account_name_selects_the_account() {
    let mut state = InboxUi::ready();
    show_protocol(&mut state.snapshot, ProtocolId::WhatsApp);
    state.snapshot.apply(AdapterEvent::Account {
        protocol: ProtocolId::WhatsApp,
        state: AccountState::Linked,
    });
    state.snapshot.select_protocol(ProtocolId::Telegram);
    let mut harness = harness(state);
    // The WhatsApp chat list loads, so its spinner keeps repainting.
    harness.run_steps(3);
    let name = harness
        .query_all(
            By::new()
                .role(egui::accesskit::Role::Label)
                .label("WhatsApp"),
        )
        .map(|node| node.rect())
        .min_by(|a, b| a.left().total_cmp(&b.left()))
        .expect("the name label of the WhatsApp row");
    let at = egui::pos2(name.center().x, name.center().y);
    click_at(&mut harness, at);
    assert_eq!(harness.state().snapshot.pane.protocol, ProtocolId::WhatsApp);
    let telegram = harness
        .query_all(
            By::new()
                .role(egui::accesskit::Role::Label)
                .label("Telegram"),
        )
        .map(|node| node.rect())
        .min_by(|a, b| a.left().total_cmp(&b.left()))
        .expect("the name label of the Telegram row");
    click_at(
        &mut harness,
        egui::pos2(telegram.center().x, telegram.center().y),
    );
    assert_eq!(harness.state().snapshot.pane.protocol, ProtocolId::Telegram);
}

/// The first Slack workspace has no row in the sidebar, so its entry in Add
/// account starts the install.
#[test]
fn add_account_starts_the_install_of_the_first_slack_workspace() {
    let mut state = InboxUi::ready();
    show_protocol(&mut state.snapshot, ProtocolId::Slack);
    let mut harness = harness(state);
    harness.run_steps(3);
    harness.get_by_label("Add account").click();
    harness.run_steps(3);
    harness.get_by_label_contains("Slack.").click();
    harness.run_steps(3);
    assert_eq!(
        harness.state().account_intents,
        [Intent::Slack(thinwire_core::SlackIntent::Connect)]
    );
}

/// ADR 0014: Add account opens the list of services, also with a linked
/// Telegram account. Esc closes it. A second account row has its number,
/// Link, and Remove. Account 0 has neither button.
#[test]
fn add_account_lists_the_services_and_a_second_row_has_link_and_remove() {
    let mut state = InboxUi::ready();
    let second = ProtocolId::account(thinwire_protocol::ProtocolKind::Telegram, 1).expect("slot");
    assert!(state.snapshot.add_account_row(second));
    let mut harness = harness(state);
    harness.run_steps(3);
    harness.get_by_label("Add account").click();
    harness.run_steps(3);
    harness.get_by_label_contains("Telegram. ").click();
    harness.run_steps(3);
    assert!(
        harness.query_by_label_contains("WhatsApp. ").is_none(),
        "a hidden service has no entry"
    );
    harness.key_press(egui::Key::Escape);
    harness.run_steps(3);
    harness.get_by_label("Link").click();
    harness.run_steps(2);
    harness.get_by_label("Remove Telegram 2").click();
    harness.run_steps(2);
    assert!(harness.query_by_label("Remove Telegram").is_none());
    assert!(harness.query_all_by_label("Telegram 2").next().is_some());
    assert_eq!(
        harness.state().account_intents,
        vec![
            Intent::AddAccount(thinwire_protocol::ProtocolKind::Telegram),
            Intent::LinkAccount(second),
            Intent::RemoveAccount(second),
        ]
    );
}

/// A right click on an account row offers "Move up" and "Move down". A
/// linked account row also offers "Unlink…", with the account in its name. The item opens a question that says what the unlink does.
/// Cancel and Esc send nothing. Only Unlink sends the intent. A row that is
/// not linked has no "Unlink…". The Menu key opens the same menu for the row
/// that has the keyboard focus.
#[test]
fn a_linked_account_row_unlinks_after_a_question() {
    let mut state = InboxUi::ready();
    let second = ProtocolId::account(thinwire_protocol::ProtocolKind::Telegram, 1).expect("slot");
    assert!(state.snapshot.add_account_row(second));
    let mut harness = harness(state);
    harness.run();
    let row = |harness: &Harness<'static, InboxUi>, label: &str| {
        harness
            .query_all(By::new().role(egui::accesskit::Role::Button).label(label))
            .map(|node| node.rect())
            .min_by(|a, b| a.left().total_cmp(&b.left()))
            .expect("the account row")
            .center()
    };
    let right_click = |harness: &mut Harness<'static, InboxUi>, pos: egui::Pos2| {
        harness.hover_at(pos);
        harness.event(egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Secondary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        });
        harness.event(egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Secondary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        });
        harness.run();
    };

    // The second account is not linked: its menu has no "Unlink…". The
    // menu moves the account up, and the order is saved.
    let pos = row(&harness, "Telegram 2");
    right_click(&mut harness, pos);
    assert!(harness.query_by_label("Unlink Telegram 2").is_none());
    harness.get_by_label("Move up: Telegram 2").click();
    harness.run();
    harness.run();
    let order = harness.state().snapshot.account_order();
    let place = |account: ProtocolId| order.iter().position(|known| *known == account);
    assert!(place(second) < place(ProtocolId::Telegram), "{order:?}");
    assert_eq!(harness.state().settings.account_order(), order);
    assert!(row(&harness, "Telegram 2").y < row(&harness, "Telegram").y);

    // A drag with Cmd or Ctrl held moves the account too: one place when
    // the pointer leaves the row at its bottom.
    let from = row(&harness, "Telegram 2");
    let to = row(&harness, "Telegram") + egui::vec2(0.0, 2.0);
    harness.hover_at(from);
    harness.event_modifiers(
        egui::Event::PointerButton {
            pos: from,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::COMMAND,
        },
        egui::Modifiers::COMMAND,
    );
    harness.run();
    harness.event_modifiers(egui::Event::PointerMoved(to), egui::Modifiers::COMMAND);
    harness.run();
    harness.run();
    harness.event(egui::Event::PointerButton {
        pos: to,
        button: egui::PointerButton::Primary,
        pressed: false,
        modifiers: egui::Modifiers::NONE,
    });
    harness.run();
    assert!(
        row(&harness, "Telegram").y < row(&harness, "Telegram 2").y,
        "the drag moved the account down"
    );
    assert_eq!(
        harness.state().settings.account_order(),
        harness.state().snapshot.account_order()
    );

    // The menu of an account that is not linked removes it. The collapsed
    // sidebar has no Remove button.
    let pos = row(&harness, "Telegram 2");
    right_click(&mut harness, pos);
    harness.get_by_label("Link account: Telegram 2");
    harness.get_by_label("Remove account: Telegram 2").click();
    harness.run();
    harness.run();
    assert_eq!(
        harness.state().account_intents,
        vec![Intent::RemoveAccount(second)]
    );
    harness.state_mut().account_intents.clear();

    let pos = row(&harness, "Telegram");
    right_click(&mut harness, pos);
    harness.get_by_label("Unlink Telegram").click();
    harness.run();
    harness.get_by_label("Unlink Telegram?");
    harness.get_by_label(thinwire_core::state::unlink_notice(
        thinwire_protocol::ProtocolKind::Telegram,
    ));
    harness.get_by_label("Cancel").click();
    harness.run();
    assert!(harness.query_by_label("Unlink Telegram?").is_none());
    assert!(
        harness.state().account_intents.is_empty(),
        "Cancel sends nothing"
    );

    right_click(&mut harness, pos);
    harness.get_by_label("Unlink Telegram").click();
    harness.run();
    harness.key_press(egui::Key::Escape);
    harness.run();
    assert!(harness.query_by_label("Unlink Telegram?").is_none());
    assert!(
        harness.state().account_intents.is_empty(),
        "Esc sends nothing"
    );

    right_click(&mut harness, pos);
    harness.get_by_label("Unlink Telegram").click();
    harness.run();
    harness.get_by_label("Unlink").click();
    harness.run();
    assert!(harness.query_by_label("Unlink Telegram?").is_none());
    assert_eq!(
        harness.state().account_intents,
        vec![Intent::UnlinkAccount(ProtocolId::Telegram)]
    );

    // The keyboard: the Menu key on the row that has the focus.
    harness
        .query_all(
            By::new()
                .role(egui::accesskit::Role::Button)
                .label("Telegram"),
        )
        .min_by(|a, b| a.rect().left().total_cmp(&b.rect().left()))
        .expect("the account row")
        .focus();
    harness.run();
    harness.key_press(egui::Key::Menu);
    harness.run();
    harness.get_by_label("Unlink Telegram");
}

/// An open topic shows Back, and the chat name in the header is a link.
/// Both go back to the topic list of that chat.
#[test]
fn back_and_the_breadcrumb_open_the_topic_list() {
    use thinwire_protocol::{ChatTopic, MessageTopic};

    let mut state = InboxUi::ready();
    let mut forum = telegram_chat(9, "Camp forum", 30);
    forum.has_topics = true;
    state.snapshot.apply(AdapterEvent::ConversationUpsert {
        conversation: forum,
    });
    let trail = MessageTopic::Forum(2);
    state.snapshot.apply(AdapterEvent::TopicUpsert {
        topic: ChatTopic {
            protocol: ProtocolId::Telegram,
            conversation_id: "telegram:9".into(),
            topic: trail,
            name: "Trail".into(),
            unread: 0,
            last_at: 1,
            general: false,
            hidden: false,
            closed: false,
            muted: false,
        },
    });
    state.snapshot.select_conversation("telegram:9".into());
    assert!(state.snapshot.select_topic("telegram:9".into(), trail));
    let mut harness = harness(state);
    // The topic history loads, so its spinner keeps repainting.
    harness.run_steps(3);
    harness
        .get_by_role_and_label(egui::accesskit::Role::Button, "Back to topics")
        .click();
    harness.run_steps(3);
    assert_eq!(harness.state().snapshot.pane.topic, None);
    assert_eq!(
        harness.state().snapshot.pane.conversation.as_deref(),
        Some("telegram:9")
    );
    assert!(
        harness.query_by_label("Back to topics").is_none(),
        "the topic list has no Back"
    );

    // The chat name of the breadcrumb is the rightmost "Camp forum" label.
    assert!(
        harness
            .state_mut()
            .snapshot
            .select_topic("telegram:9".into(), trail)
    );
    harness.run_steps(3);
    let crumb = harness
        .query_all(
            By::new()
                .role(egui::accesskit::Role::Label)
                .label("Camp forum"),
        )
        .max_by(|a, b| a.rect().left().total_cmp(&b.rect().left()))
        .expect("the breadcrumb");
    crumb.click();
    harness.run_steps(3);
    assert_eq!(harness.state().snapshot.pane.topic, None);
}

/// A press and a release of the main button at one point. The new account
/// can show a spinner, so this runs a fixed number of frames.
fn click_at(harness: &mut Harness<'static, InboxUi>, pos: egui::Pos2) {
    harness.hover_at(pos);
    harness.run_steps(2);
    for pressed in [true, false] {
        harness.event(egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        });
    }
    harness.run_steps(2);
}

/// Dropped photos and videos show in the tray above the field. A file of
/// another kind is skipped with a note. Remove takes one file out.
#[test]
fn dropped_files_show_in_the_tray_and_remove_takes_one_out() {
    let mut state = InboxUi::ready();
    state.snapshot.select_conversation("telegram:1".into());
    let mut harness = harness(state);
    harness.run_steps(3);
    harness.input_mut().dropped_files =
        ["/home/a/cat.png", "/home/a/notes.pdf", "/home/a/clip.mp4"]
            .into_iter()
            .map(|path| std::sync::Arc::new(Dropped(path.into())) as egui::DroppedFileHandle)
            .collect();
    harness.run_steps(3);
    assert_eq!(harness.state().snapshot.compose_attachments().len(), 2);
    harness.get_by_label("Only photos and videos can be attached.");
    harness
        .get_by_role_and_label(egui::accesskit::Role::Button, "Remove cat.png")
        .click();
    harness.run_steps(3);
    let left: Vec<String> = harness
        .state()
        .snapshot
        .compose_attachments()
        .iter()
        .map(thinwire_protocol::OutgoingFile::file_name)
        .collect();
    assert_eq!(left, ["clip.mp4"]);
    assert!(
        !harness
            .get_by_role_and_label(egui::accesskit::Role::Button, "Send")
            .accesskit_node()
            .is_disabled(),
        "a file with no text can go"
    );
}

/// A file dropped on the window, for a test. It has a path and no bytes.
#[derive(Debug)]
struct Dropped(std::path::PathBuf);

impl egui::DroppedFile for Dropped {
    fn path(&self) -> &std::path::Path {
        &self.0
    }

    fn bytes(&self) -> Result<Vec<u8>, String> {
        Err("a test file has no bytes".into())
    }
}

/// The account info view keeps Ban risk. It opens the same README text.
#[test]
fn ban_risk_opens_the_same_notice() {
    let mut state = InboxUi::ready();
    show_protocol(&mut state.snapshot, ProtocolId::WhatsApp);
    state.snapshot.apply(AdapterEvent::Account {
        protocol: ProtocolId::WhatsApp,
        state: AccountState::Linked,
    });
    state.snapshot.select_protocol(ProtocolId::WhatsApp);
    let mut harness = harness(state);
    harness.run();
    harness
        .get_by_role_and_label(egui::accesskit::Role::Button, "Ban risk")
        .click();
    harness.run();
    assert_eq!(
        harness.state().snapshot.notice_review(),
        Some(ProtocolId::WhatsApp)
    );
    harness.get_by_label(thinwire_protocol::CRITIC_BULLET_1);
    assert!(
        harness.query_all_by_label("Ban risk").count() >= 2,
        "the button and the window title both say Ban risk"
    );
}

/// Signal account info says Risk. The review window uses that title and
/// omits the README sentence that only describes the screen.
#[test]
fn signal_risk_opens_the_same_notice() {
    use thinwire_core::signal_notice::SIGNAL_NOTICE_RISK;

    let mut state = InboxUi::ready();
    show_protocol(&mut state.snapshot, ProtocolId::Signal);
    state.snapshot.apply(AdapterEvent::Account {
        protocol: ProtocolId::Signal,
        state: AccountState::Linked,
    });
    state.snapshot.select_protocol(ProtocolId::Signal);
    let mut harness = harness(state);
    harness.run();
    assert!(
        harness
            .query_by_role_and_label(egui::accesskit::Role::Button, "Ban risk")
            .is_none()
    );
    harness
        .get_by_role_and_label(egui::accesskit::Role::Button, "Risk")
        .click();
    harness.run();
    assert_eq!(
        harness.state().snapshot.notice_review(),
        Some(ProtocolId::Signal)
    );
    harness.get_by_label(SIGNAL_NOTICE_RISK);
    assert!(
        harness.query_all_by_label("Risk").count() >= 2,
        "the button and the window title both say Risk"
    );
    assert!(
        harness
            .query_by_label(
                "The app shows a full-screen notice with this text before any provisioning QR code.",
            )
            .is_none()
    );
}

/// "Loading chats…" while the linked account still syncs. "No chats yet."
/// after that sync, when the account has no chats.
#[test]
fn the_middle_column_empty_states_are_on_screen() {
    use thinwire_core::state::{LOADING_CHATS_STATUS, NO_CHATS_YET};

    let mut loading = InboxUi::ready();
    clear_telegram_chats(&mut loading);
    loading.snapshot.refresh_visible();
    assert_eq!(
        loading.snapshot.inbox_placeholder(),
        Some(LOADING_CHATS_STATUS)
    );
    let mut loading_ui = harness(loading);
    // The loading row draws a spinner, so `run` does not settle.
    loading_ui.run_steps(2);
    let account = loading_ui
        .query_all(
            By::new()
                .role(egui::accesskit::Role::Button)
                .label("Telegram"),
        )
        .map(|node| node.rect())
        .min_by(|a, b| a.left().total_cmp(&b.left()))
        .expect("account rail");
    let in_the_chat_column = loading_ui
        .query_all(By::new().label(LOADING_CHATS_STATUS))
        .any(|node| node.rect().left() >= account.right() - 1.0);
    assert!(in_the_chat_column, "Loading chats… is in the middle column");

    let mut empty = InboxUi::ready();
    clear_telegram_chats(&mut empty);
    empty.snapshot.apply(AdapterEvent::ChatListLoaded {
        protocol: ProtocolId::Telegram,
    });
    assert_eq!(empty.snapshot.inbox_placeholder(), Some(NO_CHATS_YET));
    let mut empty_ui = harness(empty);
    empty_ui.run_steps(2);
    empty_ui.get_by_label(NO_CHATS_YET);
    assert!(empty_ui.query_by_label(LOADING_CHATS_STATUS).is_none());
}

fn clear_telegram_chats(state: &mut InboxUi) {
    for id in ["telegram:1", "telegram:2"] {
        state.snapshot.apply(AdapterEvent::ConversationRemoved {
            protocol: ProtocolId::Telegram,
            id: id.into(),
        });
    }
}

/// A helper that runs changes nothing on the row.
#[test]
fn a_running_helper_row_shows_its_normal_state() {
    let mut harness = harness(InboxUi::with_whatsapp_helper(HelperState::Running));
    harness.run();
    assert!(harness.query_by_label("Helper stopped.").is_none());
    assert!(harness.query_by_label("Helper is busy…").is_none());
    assert!(harness.query_by_label("Restart").is_none());
}

/// #153: the thread header mutes and unmutes the open chat in thinwire.
/// The row reads "muted" for AccessKit.
#[test]
fn the_header_button_mutes_and_unmutes_the_open_chat() {
    let mut harness = harness(InboxUi::ready());
    harness.run();
    harness
        .get_by_role_and_label(egui::accesskit::Role::Button, "Mute")
        .click();
    harness.run();
    assert!(
        harness
            .state()
            .settings
            .chat_mutes()
            .contains(ProtocolId::Telegram, "telegram:1")
    );
    harness.get_by_role_and_label(egui::accesskit::Role::Button, "Ada, muted");
    harness
        .get_by_role_and_label(egui::accesskit::Role::Button, "Unmute")
        .click();
    harness.run();
    assert!(
        !harness
            .state()
            .settings
            .chat_mutes()
            .contains(ProtocolId::Telegram, "telegram:1")
    );
    harness.get_by_role_and_label(egui::accesskit::Role::Button, "Mute");
}

/// A right click on a chat row with unread messages offers "Mark as read".
/// It clears the count and asks the adapter. A chat with no unread message
/// has no such item.
#[test]
fn the_row_menu_marks_a_chat_read() {
    let mut state = InboxUi::ready();
    let mut bob = telegram_chat(2, "Bob", 5);
    bob.unread = 4;
    state
        .snapshot
        .apply(AdapterEvent::ConversationUpsert { conversation: bob });
    state.snapshot.take_commands();
    let mut harness = harness(state);
    harness.run();
    harness
        .query_all(
            By::new()
                .role(egui::accesskit::Role::Button)
                .label_contains("Bob"),
        )
        .next()
        .expect("the row of Bob")
        .click_secondary();
    harness.run();
    harness
        .get_by_role_and_label(egui::accesskit::Role::Button, "Mark as read")
        .click();
    harness.run();
    let state = harness.state_mut();
    assert_eq!(
        state
            .snapshot
            .conversation(ProtocolId::Telegram, "telegram:2")
            .map(|row| row.unread),
        Some(0)
    );
    assert!(state.snapshot.take_commands().contains(
        &thinwire_protocol::AdapterCommand::MarkRead {
            protocol: ProtocolId::Telegram,
            conversation_id: "telegram:2".into(),
        }
    ));
    harness.key_press(egui::Key::Escape);
    harness.run();
    harness
        .query_all(
            By::new()
                .role(egui::accesskit::Role::Button)
                .label_contains("Bob"),
        )
        .next()
        .expect("the row of Bob")
        .click_secondary();
    harness.run();
    assert!(
        harness.query_by_label("Mark as read").is_none(),
        "nothing is unread now"
    );
}

/// #486: the menu of a group row has the three levels. A chat with one
/// person has no "Only mentions". In a chat that Telegram mutes, the menu
/// still has a choice when Telegram lets mentions through.
#[test]
fn the_row_menu_sets_the_notification_level() {
    use egui::accesskit::Role::{Button, RadioButton};
    use thinwire_core::NotifyLevel;

    let mut state = InboxUi::ready();
    for (id, title, muted) in [(3, "Club", false), (4, "Team", true)] {
        let mut group = telegram_chat(id, title, 1);
        group.is_group = true;
        group.muted = muted;
        group.mentions_notify = muted;
        state.snapshot.apply(AdapterEvent::ConversationUpsert {
            conversation: group,
        });
    }
    let mut harness = harness(state);
    harness.run();
    let level = |harness: &Harness<'_, InboxUi>, id: &str| {
        let mutes = harness.state().settings.chat_mutes();
        mutes.level(ProtocolId::Telegram, id)
    };

    harness
        .get_by_role_and_label(Button, "Bob")
        .click_secondary();
    harness.run();
    harness.get_by_role_and_label(RadioButton, "All messages");
    assert!(harness.query_by_label("Only mentions").is_none());
    harness.key_press(egui::Key::Escape);
    harness.run();

    harness
        .get_by_role_and_label(Button, "Club")
        .click_secondary();
    harness.run();
    harness
        .get_by_role_and_label(RadioButton, "Only mentions")
        .click();
    harness.run();
    assert_eq!(level(&harness, "telegram:3"), NotifyLevel::Mentions);
    assert!(
        harness.query_by_label("Only mentions").is_none(),
        "the menu closes"
    );
    harness.get_by_role_and_label(Button, "Club");

    harness
        .get_by_role_and_label(Button, "Team, muted")
        .click_secondary();
    harness.run();
    harness.get_by_role_and_label(Button, "Muted in Telegram");
    assert!(harness.query_by_label("All messages").is_none());
    harness
        .get_by_role_and_label(RadioButton, "Nothing")
        .click();
    harness.run();
    assert_eq!(level(&harness, "telegram:4"), NotifyLevel::Nothing);
}

/// #153: a right click on a row mutes that chat. A chat muted in the
/// protocol shows a disabled "Muted in Telegram": only Telegram unmutes it.
#[test]
fn the_row_menu_mutes_a_chat_and_a_protocol_mute_wins() {
    let mut state = InboxUi::ready();
    let mut muted = telegram_chat(3, "Cy", 1);
    muted.muted = true;
    state.snapshot.apply(AdapterEvent::ConversationUpsert {
        conversation: muted,
    });
    let mut harness = harness(state);
    harness.run();
    harness
        .get_by_role_and_label(egui::accesskit::Role::Button, "Bob")
        .click_secondary();
    harness.run();
    harness
        .get_by_role_and_label(egui::accesskit::Role::RadioButton, "Nothing")
        .click();
    harness.run();
    assert!(
        harness
            .state()
            .settings
            .chat_mutes()
            .contains(ProtocolId::Telegram, "telegram:2")
    );

    harness
        .get_by_role_and_label(egui::accesskit::Role::Button, "Cy, muted")
        .click();
    harness.step();
    harness
        .state_mut()
        .snapshot
        .apply(AdapterEvent::HistoryLoaded {
            protocol: ProtocolId::Telegram,
            conversation_id: "telegram:3".into(),
            store_cursor: None,
        });
    harness.run();
    let header = harness.get_by_role_and_label(egui::accesskit::Role::Button, "Muted in Telegram");
    assert!(
        header.accesskit_node().is_disabled(),
        "only Telegram unmutes it"
    );
    assert!(
        harness.query_by_label("Unmute").is_none(),
        "no thinwire unmute for a protocol mute"
    );

    harness
        .get_by_role_and_label(egui::accesskit::Role::Button, "Cy, muted")
        .click_secondary();
    harness.run();
    let menu_items: Vec<_> = harness
        .query_all(
            By::new()
                .role(egui::accesskit::Role::Button)
                .label("Muted in Telegram"),
        )
        .collect();
    assert!(
        menu_items.len() >= 2,
        "header and row menu both show the protocol mute"
    );
    for item in &menu_items {
        assert!(
            item.accesskit_node().is_disabled(),
            "the row menu item stays disabled"
        );
    }
    harness.get_by_label("Only Telegram can unmute it");
}

#[test]
fn a_click_on_the_preview_opens_that_chat() {
    let mut harness = harness(InboxUi::ready());
    harness.run();
    assert_eq!(
        harness.state().snapshot.pane.conversation.as_deref(),
        Some("telegram:1")
    );
    harness.get_by_label("seen from Bob").click();
    harness.step();
    assert_eq!(
        harness.state().snapshot.pane.conversation.as_deref(),
        Some("telegram:2")
    );
    harness.get_by_role_and_label(egui::accesskit::Role::Button, "Bob");
}

#[test]
fn arrows_move_the_highlight_and_enter_opens_it() {
    let mut harness = harness(InboxUi::ready());
    harness.run();
    harness.key_press(egui::Key::ArrowDown);
    harness.step();
    assert_eq!(
        harness.state().snapshot.pane.conversation.as_deref(),
        Some("telegram:1"),
        "an arrow does not replace the open chat"
    );
    assert_eq!(
        harness.state().snapshot.pane.focused_row.as_deref(),
        Some("telegram:2")
    );
    assert!(harness.state_mut().snapshot.take_scroll_to_focused());
    assert!(!harness.state().snapshot.wants_focus_compose());
    assert!(
        harness.state_mut().snapshot.take_commands().is_empty(),
        "an arrow does not open the chat"
    );
    harness.state_mut().focus_retry = true;
    harness.step();
    harness.key_press(egui::Key::Enter);
    harness.step();
    assert_eq!(
        harness.state().snapshot.pane.conversation.as_deref(),
        Some("telegram:1"),
        "Enter on a thread control does not open the highlighted chat"
    );
    harness.state_mut().focus_retry = false;
    harness
        .ctx
        .memory_mut(|memory| memory.surrender_focus(egui::Id::unique("thread-retry")));
    harness.step();
    harness.key_press(egui::Key::Enter);
    harness.step();
    assert!(harness.state().snapshot.wants_focus_compose());
    assert!(
        harness
            .state_mut()
            .snapshot
            .take_commands()
            .iter()
            .any(|command| matches!(command, thinwire_protocol::AdapterCommand::OpenChat { .. }))
    );
}

#[test]
fn tab_to_a_row_then_enter_opens_it() {
    let mut harness = harness(InboxUi::ready());
    harness.run();
    let mut landed = false;
    for _ in 0..40 {
        harness.key_press(egui::Key::Tab);
        harness.step();
        if harness.state().snapshot.pane.focused_row.as_deref() == Some("telegram:2") {
            landed = true;
            break;
        }
    }
    assert!(landed, "Tab reaches Bob and moves the highlight");
    assert_eq!(
        harness.state().snapshot.pane.conversation.as_deref(),
        Some("telegram:1"),
        "Tab does not open the chat"
    );
    harness.state_mut().selects = 0;
    harness.key_press(egui::Key::Enter);
    harness.step();
    assert_eq!(harness.state().selects, 1, "Enter sends one open");
    assert_eq!(
        harness.state().snapshot.pane.conversation.as_deref(),
        Some("telegram:2")
    );
}

#[test]
fn accesskit_selected_is_the_open_chat() {
    let mut harness = harness(InboxUi::ready());
    harness.run();
    harness.key_press(egui::Key::ArrowDown);
    harness.step();
    let ada = harness.get_by_role_and_label(egui::accesskit::Role::Button, "Ada");
    let bob = harness.get_by_role_and_label(egui::accesskit::Role::Button, "Bob");
    assert_eq!(
        ada.accesskit_node().toggled(),
        Some(egui::accesskit::Toggled::True),
        "the open chat stays selected"
    );
    assert_eq!(
        bob.accesskit_node().toggled(),
        Some(egui::accesskit::Toggled::False),
        "the highlight is not selected"
    );
}

#[test]
fn arrow_down_twice_keeps_the_highlight_on_row_3() {
    let mut state = InboxUi::ready();
    let mut conversation = telegram_chat(3, "Cara", 1);
    conversation.preview = "seen from Cara".into();
    state
        .snapshot
        .apply(AdapterEvent::ConversationUpsert { conversation });
    let mut harness = harness(state);
    harness.run();
    harness.key_press(egui::Key::ArrowDown);
    harness.step();
    harness.key_press(egui::Key::ArrowDown);
    harness.step();
    assert_eq!(
        harness.state().snapshot.pane.focused_row.as_deref(),
        Some("telegram:3")
    );
    harness.step();
    harness.step();
    assert_eq!(
        harness.state().snapshot.pane.focused_row.as_deref(),
        Some("telegram:3"),
        "the highlight stays on row 3"
    );
}

fn chat_message(id: &str, body: &str, sent_at: i64) -> ChatMessage {
    ChatMessage {
        protocol: ProtocolId::Telegram,
        conversation_id: "telegram:1".into(),
        id: id.into(),
        body: body.into(),
        outbound: false,
        delivery: Delivery::Sent,
        sent_at,
        arrival: thinwire_protocol::Arrival::History,
        topic: None,
        links: Vec::new(),
        photo: None,
        audio: None,
        video: None,
        file: None,
        reactions: Vec::new(),
        reply_quote: None,
        reply_to: None,
        edited: false,
        keyboard: None,
        link_preview: None,
        sender_id: Some(thinwire_protocol::UserId::new("Ada")),
        mentions_me: false,
    }
}

/// Messages that come while the window has no focus do not pull the
/// thread down, and an "Unread messages" line shows over the first one.
/// Focus does not read them: the user scrolls to them first (2026-12-10).
#[test]
fn messages_from_a_blur_wait_under_an_unread_line_until_the_user_scrolls() {
    let mut state = InboxUi::ready();
    state.apply_hints = true;
    for index in 0..30 {
        state.snapshot.apply(AdapterEvent::MessageReceived {
            message: chat_message(
                &format!("telegram:1:{index}"),
                &format!("older line {index}"),
                1_790_000_000 + index,
            ),
        });
    }
    state.snapshot.apply(AdapterEvent::HistoryLoaded {
        protocol: ProtocolId::Telegram,
        conversation_id: "telegram:1".into(),
        store_cursor: None,
    });
    let mut harness = harness(state);
    for _ in 0..4 {
        harness.step();
    }
    assert!(harness.query_all_by_label("older line 29").next().is_some());
    harness.state_mut().snapshot.set_window_focus(false);
    harness.state_mut().snapshot.sync_viewed();
    for (index, body) in [(30, "away one"), (31, "away two")] {
        let mut message = chat_message(&format!("telegram:1:{index}"), body, 1_790_000_000 + index);
        message.arrival = thinwire_protocol::Arrival::Live;
        harness
            .state_mut()
            .snapshot
            .apply(AdapterEvent::MessageReceived { message });
    }
    for _ in 0..4 {
        harness.step();
    }
    assert_eq!(
        harness.state().snapshot.unseen_in_open_thread(),
        Some("telegram:1:30")
    );
    let view = harness.get_by_label("Jump to latest message").rect();
    let line = harness.get_by_label("Unread messages").rect();
    assert!(
        line.top() >= view.top() - 400.0,
        "the unread line is near the old bottom"
    );
    // The thread is right of the chat list, where a preview can show it too.
    let away = harness
        .get_all_by_label("away two")
        .map(|node| node.rect())
        .max_by(|left, right| left.left().total_cmp(&right.left()))
        .expect("bubble");
    let compose = harness.get_by_label("Message").rect();
    assert!(
        away.top() >= compose.top(),
        "the new message waits under the view: {away:?} compose {compose:?}"
    );

    harness.state_mut().snapshot.set_window_focus(true);
    for _ in 0..4 {
        harness.step();
    }
    assert!(
        harness.state().snapshot.unseen_in_open_thread().is_some(),
        "focus alone does not read the new messages"
    );

    harness.get_by_label("Jump to latest message").click();
    for _ in 0..8 {
        harness.step();
    }
    assert_eq!(harness.state().snapshot.unseen_in_open_thread(), None);
}

/// A click on the quote of a reply asks the thread to scroll to the
/// message it answers. The next frame uses that request.
#[test]
fn a_reply_to_a_message_that_is_not_loaded_shows_the_quote_it_carries() {
    let mut state = InboxUi::ready();
    let mut answer = chat_message("telegram:1:9", "Obrigada", 1_790_300_000);
    answer.reply_to = Some("telegram:1:1".into());
    answer.reply_quote = Some(thinwire_protocol::ReplyQuote {
        sender_id: Some(thinwire_protocol::UserId::new("Bibi")),
        text: "Pergunta no chat".into(),
    });
    let mut bare = chat_message("telegram:1:10", "Sem citação", 1_790_300_100);
    bare.reply_to = Some("telegram:1:2".into());
    for message in [answer, bare] {
        state
            .snapshot
            .apply(AdapterEvent::MessageReceived { message });
    }
    let mut harness = harness(state);
    harness.run();
    assert!(harness.query_by_label("Pergunta no chat").is_some());
    assert_eq!(
        harness.query_all_by_label("An older message").count(),
        1,
        "only the reply with no quote"
    );
}

#[test]
fn a_click_on_a_reply_quote_scrolls_to_the_replied_message() {
    let mut state = InboxUi::ready();
    state.apply_hints = true;
    let question = chat_message("telegram:1:8", "Which series?", 1_790_299_000);
    let mut answer = chat_message("telegram:1:9", "Visionquest", 1_790_300_000);
    answer.reply_to = Some("telegram:1:8".into());
    for message in [question, answer] {
        state
            .snapshot
            .apply(AdapterEvent::MessageReceived { message });
    }
    let mut harness = harness(state);
    harness.run();
    assert_eq!(harness.state().snapshot.wants_scroll_to_message(), None);
    harness
        .get_by_role_and_label(egui::accesskit::Role::Link, "Show the replied message")
        .click();
    // The glow on the replied bubble repaints for 1.5 s, so run a few frames.
    harness.run_steps(3);
    assert_eq!(harness.state().scrolled_to, ["telegram:1:8"]);
    assert_eq!(harness.state().snapshot.wants_scroll_to_message(), None);
}

/// A right click on a bubble opens its menu. Delete asks first, with "Also
/// delete for everyone" for an own message. A reply shows the message it
/// answers, and a click on a reaction adds it.
#[test]
fn a_right_click_opens_the_message_menu_and_delete_asks() {
    let mut state = InboxUi::ready();
    let mut theirs = chat_message("telegram:1:8", "Their line", 1_790_299_000);
    theirs.reactions = vec![thinwire_protocol::Reaction {
        emoji: "👍".into(),
        count: 2,
        mine: false,
        names: vec!["Ada".into()],
    }];
    let mut own = chat_message("telegram:1:9", "My own line", 1_790_300_000);
    own.outbound = true;
    own.sender_id = None;
    own.reply_to = Some("telegram:1:8".into());
    for message in [theirs, own] {
        state
            .snapshot
            .apply(AdapterEvent::MessageReceived { message });
    }
    let mut harness = harness(state);
    harness.run();
    assert!(
        harness.query_all_by_label("Their line").count() >= 2,
        "the row and the quote of the reply"
    );
    harness.get_by_label("👍 2").hover();
    harness.run_steps(40);
    assert!(
        harness.query_by_label("👍 Ada and 1 more").is_some(),
        "the tooltip names who reacted"
    );
    harness.get_by_label("👍 2").click();
    harness.run();
    assert!(matches!(
        harness.state_mut().message_intents.pop(),
        Some(Intent::React { emoji, add: true, .. }) if emoji == "👍"
    ));

    harness
        .get_by_role_and_label(egui::accesskit::Role::Pane, "My own line (sent)")
        .click_secondary();
    harness.run();
    harness.get_by_label("Reply");
    harness.get_by_label("Copy text");
    harness.get_by_label("Delete…").click();
    harness.run();
    harness.get_by_label("Also delete for everyone").click();
    harness.run();
    harness.get_by_label("Delete").click();
    harness.run();
    assert_eq!(
        harness.state_mut().message_intents,
        vec![Intent::DeleteMessage {
            protocol: ProtocolId::Telegram,
            conversation_id: "telegram:1".into(),
            message_id: "telegram:1:9".into(),
            for_everyone: true,
        }]
    );
    assert!(
        harness.query_by_label("Also delete for everyone").is_none(),
        "the question closed"
    );
}

/// ADR 0017: a window request of the CLI or the MCP server acts on the
/// real thread UI: the tree names the compose field, typed text goes into
/// it, and a secondary click on a bubble opens the message menu.
#[test]
fn window_requests_type_into_the_compose_field_and_open_the_message_menu() {
    use thinwire_core::control::{Command, Replier, Reply, Target};

    fn ask(harness: &mut Harness<'static, InboxUi>, command: Command) -> Reply {
        let (replier, reply) = Replier::channel();
        let slot = std::sync::Arc::new(std::sync::Mutex::new(Some(replier)));
        super::ui_control::queue(&harness.ctx, command, slot);
        for _ in 0..10 {
            harness.step();
            if let Ok(reply) = reply.try_recv() {
                return reply;
            }
        }
        panic!("no reply");
    }
    fn named(name: &str) -> Target {
        Target {
            name: Some(name.into()),
            ..Target::default()
        }
    }

    let mut state = InboxUi::ready();
    let mut own = chat_message("telegram:1:9", "My own line", 1_790_300_000);
    own.outbound = true;
    own.sender_id = None;
    state
        .snapshot
        .apply(AdapterEvent::MessageReceived { message: own });
    let mut harness = harness(state);
    harness.run();

    let Reply::UiTree { widgets } = ask(&mut harness, Command::UiTree) else {
        panic!("not a tree");
    };
    assert!(
        widgets
            .iter()
            .any(|w| w.name == "Message" && w.actions.contains(&"set_value".to_owned())),
        "the compose field is in the tree"
    );
    assert!(matches!(
        ask(
            &mut harness,
            Command::UiType {
                text: "typed by a program".into(),
                target: named("Message"),
            }
        ),
        Reply::Done
    ));
    harness.run();
    let Reply::UiTree { widgets } = ask(&mut harness, Command::UiTree) else {
        panic!("not a tree");
    };
    assert!(
        widgets
            .iter()
            .any(|w| w.name == "Message" && w.value.as_deref() == Some("typed by a program")),
        "the text is in the compose field"
    );
    assert!(matches!(
        ask(
            &mut harness,
            Command::UiClick {
                target: named("My own line (sent)"),
                button: Some("secondary".into()),
            }
        ),
        Reply::Done
    ));
    harness.run();
    harness.get_by_label("Copy text");
}

/// #515: "More reactions" in the message menu opens the emoji picker. The
/// search finds an emoji by its name, a click sends the reaction and keeps
/// the emoji as a recent one, and Esc closes the picker.
#[test]
fn more_reactions_opens_the_emoji_picker_and_a_click_reacts() {
    use egui::accesskit::Role;

    fn open_picker(harness: &mut Harness<'static, InboxUi>) {
        harness
            .get_by_role_and_label(Role::Pane, "Their line")
            .click_secondary();
        harness.run();
        harness
            .get_by_role_and_label(Role::Button, "More reactions")
            .click();
        harness.run();
    }

    let mut state = InboxUi::ready();
    state.settings = Settings::in_memory();
    state.snapshot.apply(AdapterEvent::MessageReceived {
        message: chat_message("telegram:1:8", "Their line", 1_790_299_000),
    });
    let mut harness = harness(state);
    harness.run();
    open_picker(&mut harness);
    assert!(harness.query_by_label("Reply").is_none(), "the menu closed");
    assert!(harness.query_by_label("Recent").is_none(), "no pick yet");
    for group in [
        "Smileys",
        "People",
        "Animals and nature",
        "Food",
        "Activities",
        "Travel",
        "Objects",
        "Symbols",
        "Flags",
    ] {
        harness.get_by_label(group);
    }

    harness
        .get_by_role_and_label(Role::TextInput, "Search emoji")
        .set_text_value_accesskit("PARTY POP");
    harness.run();
    assert!(harness.query_by_label("Smileys").is_none(), "only matches");
    harness.get_by_role_and_label(Role::Button, "🎉").click();
    harness.run();
    assert_eq!(
        harness.state_mut().message_intents,
        vec![Intent::React {
            protocol: ProtocolId::Telegram,
            conversation_id: "telegram:1".into(),
            message_id: "telegram:1:8".into(),
            emoji: "🎉".into(),
            add: true,
        }]
    );
    assert_eq!(harness.state().settings.recent_emoji(), ["🎉"]);
    assert!(
        harness.query_by_label("Search emoji").is_none(),
        "the picker closed"
    );

    open_picker(&mut harness);
    harness.get_by_label("Recent");
    assert_eq!(
        harness.query_all_by_label("🎉").count(),
        2,
        "in Recent and in its group"
    );
    harness.key_press(egui::Key::Escape);
    harness.run();
    assert!(
        harness.query_by_label("Search emoji").is_none(),
        "Esc closed the picker"
    );
    assert_eq!(harness.state().message_intents.len(), 1);
}

/// "All chats" shows the chats of every account in one list. A click on a
/// row of another account opens that chat, and the list stays. A click on
/// an account goes back to the list of that account.
#[test]
fn all_chats_lists_every_account_and_opens_a_chat_of_another_account() {
    use egui::accesskit::Role;

    let mut state = InboxUi::ready();
    show_only(
        &mut state.snapshot,
        &[ProtocolId::Telegram, ProtocolId::Slack],
    );
    show_protocol(&mut state.snapshot, ProtocolId::Slack);
    state.snapshot.apply(AdapterEvent::Account {
        protocol: ProtocolId::Slack,
        state: AccountState::Linked,
    });
    let mut general = telegram_chat(1, "general", 1);
    general.protocol = ProtocolId::Slack;
    general.id = "C1".into();
    general.preview = "seen in general".into();
    general.last_at += 60;
    general.unread = 3;
    state.snapshot.apply(AdapterEvent::ConversationUpsert {
        conversation: general,
    });
    state.snapshot.take_commands();
    let mut harness = harness(state);
    harness.run();
    assert!(
        harness.query_by_label("seen in general").is_none(),
        "the list of one account"
    );
    let all = harness.get_by_role_and_label(Role::Button, "All chats");
    assert_eq!(
        all.accesskit_node().toggled(),
        Some(egui::accesskit::Toggled::False)
    );
    all.click();
    harness.run();
    assert!(harness.state().snapshot.pane.all);
    let all = harness.get_by_role_and_label(Role::Button, "All chats");
    assert_eq!(
        all.accesskit_node().toggled(),
        Some(egui::accesskit::Toggled::True)
    );
    let telegram = harness.get_by_role_and_label(Role::Button, "Telegram");
    assert_eq!(
        telegram.accesskit_node().toggled(),
        Some(egui::accesskit::Toggled::False)
    );
    // The newest chat is first: the Slack chat, then the Telegram chats.
    assert!(row_top(&harness, "general") < row_top(&harness, "Ada"));
    harness.get_by_role_and_label(Role::Button, "Bob");
    assert_eq!(
        harness.state().snapshot.pane.conversation.as_deref(),
        Some("telegram:1"),
        "the open chat stays open"
    );

    harness.get_by_label("seen in general").click();
    harness.run_steps(3);
    let snapshot = &harness.state().snapshot;
    assert_eq!(snapshot.pane.protocol, ProtocolId::Slack);
    assert_eq!(snapshot.pane.conversation.as_deref(), Some("C1"));
    assert!(snapshot.pane.all, "the list stays");
    let general = harness.get_by_role_and_label(Role::Button, "general");
    assert_eq!(
        general.accesskit_node().toggled(),
        Some(egui::accesskit::Toggled::True)
    );
    harness.get_by_role_and_label(Role::Button, "Ada");

    // The arrow keys and Enter move across accounts.
    harness.key_press(egui::Key::ArrowDown);
    harness.run_steps(2);
    harness.key_press(egui::Key::Enter);
    harness.run_steps(3);
    let snapshot = &harness.state().snapshot;
    assert_eq!(snapshot.pane.protocol, ProtocolId::Telegram);
    assert!(snapshot.pane.conversation.is_some());
    assert!(snapshot.pane.all);

    harness.get_by_role_and_label(Role::Button, "Slack").click();
    harness.run_steps(3);
    let snapshot = &harness.state().snapshot;
    assert!(!snapshot.pane.all);
    assert_eq!(snapshot.pane.protocol, ProtocolId::Slack);
    assert!(harness.query_by_label("seen from Bob").is_none());
}

/// The chevron collapses the sidebar to the account tiles. A tile still
/// opens its account, and the other chevron opens the full sidebar again.
#[test]
fn the_sidebar_collapses_to_account_icons() {
    let mut harness = harness(InboxUi::ready());
    harness.run();
    harness.get_by_label("Collapse sidebar").click();
    harness.run();
    harness.run();
    assert!(harness.state().settings.rail_collapsed());
    assert!(harness.query_by_label("Collapse sidebar").is_none());
    assert!(harness.query_by_label("thinwire").is_none(), "no name");
    harness.get_by_label("Add account");
    harness.get_by_label("Settings");
    harness
        .get_by_role_and_label(egui::accesskit::Role::Button, "Telegram")
        .click();
    // The account loads its chats again, so a spinner keeps the frame busy.
    harness.run_steps(2);
    harness.get_by_label("Expand sidebar").click();
    harness.run_steps(2);
    assert!(!harness.state().settings.rail_collapsed());
    harness.get_by_label("Collapse sidebar");
}

/// Edit shows only for an own text message, and it asks the core to edit
/// that message. An edited row still opens its menu.
#[test]
fn the_message_menu_offers_edit_for_an_own_text() {
    let mut state = InboxUi::ready();
    let theirs = chat_message("telegram:1:8", "Their line", 1_790_299_000);
    let mut own = chat_message("telegram:1:9", "My own line", 1_790_300_000);
    own.outbound = true;
    own.sender_id = None;
    own.edited = true;
    for message in [theirs, own] {
        state
            .snapshot
            .apply(AdapterEvent::MessageReceived { message });
    }
    let mut harness = harness(state);
    harness.run();

    harness
        .get_by_role_and_label(egui::accesskit::Role::Pane, "Their line")
        .click_secondary();
    harness.run();
    assert!(
        harness.query_by_label("Edit").is_none(),
        "not an own message"
    );
    harness.key_press(egui::Key::Escape);
    harness.run();

    harness
        .get_by_role_and_label(egui::accesskit::Role::Pane, "My own line (edited, sent)")
        .click_secondary();
    harness.run();
    harness.get_by_label("Edit").click();
    harness.run();
    assert!(
        harness
            .state_mut()
            .message_intents
            .contains(&Intent::EditMessage {
                protocol: ProtocolId::Telegram,
                conversation_id: "telegram:1".into(),
                message_id: "telegram:1:9".into(),
            })
    );
}

fn pointer_click(
    harness: &mut Harness<'static, InboxUi>,
    pos: egui::Pos2,
    button: egui::PointerButton,
) {
    harness.hover_at(pos);
    for pressed in [true, false] {
        harness.event(egui::Event::PointerButton {
            pos,
            button,
            pressed,
            modifiers: egui::Modifiers::NONE,
        });
    }
}

/// A right click on the empty part of the line of a message, beside its
/// bubble, opens the menu of that message. Reply gives the compose field
/// the focus.
#[test]
fn a_right_click_beside_a_bubble_opens_its_menu_and_reply_focuses_compose() {
    let mut state = InboxUi::ready();
    state.apply_hints = true;
    state.snapshot.apply(AdapterEvent::MessageReceived {
        message: chat_message("telegram:1:9", "Short line", 1_790_300_000),
    });
    let mut harness = harness(state);
    harness.run();
    let bubble = bubble_rect(&harness, "Short line");
    // An inbound bubble is on the left: the right part of its line is empty.
    let beside = egui::pos2(bubble.right() + 200.0, bubble.center().y);
    pointer_click(&mut harness, beside, egui::PointerButton::Secondary);
    harness.run();
    harness.get_by_label("Reply").click();
    harness.run();
    assert!(harness.state().message_intents.contains(&Intent::ReplyTo {
        protocol: ProtocolId::Telegram,
        conversation_id: "telegram:1".into(),
        message_id: "telegram:1:9".into(),
    }));
    let compose = egui::Id::unique("thread-compose");
    assert!(
        harness.ctx.memory(|memory| memory.has_focus(compose)),
        "after Reply, the compose field has the focus"
    );
}

/// A double click on the line of a message, beside its bubble, starts a
/// reply to that message.
#[test]
fn a_double_click_beside_a_bubble_starts_a_reply() {
    let mut state = InboxUi::ready();
    state.apply_hints = true;
    state.snapshot.apply(AdapterEvent::MessageReceived {
        message: chat_message("telegram:1:9", "Short line", 1_790_300_000),
    });
    let mut harness = harness(state);
    harness.run();
    let bubble = bubble_rect(&harness, "Short line");
    let beside = egui::pos2(bubble.right() + 200.0, bubble.center().y);
    // The harness gives each pointer event a frame of its own, so the two
    // clicks are further apart than the double click time of egui.
    harness
        .ctx
        .options_mut(|options| options.input_options.max_double_click_delay = 10.0);
    pointer_click(&mut harness, beside, egui::PointerButton::Primary);
    pointer_click(&mut harness, beside, egui::PointerButton::Primary);
    harness.run();
    assert_eq!(
        harness
            .state()
            .snapshot
            .reply_target()
            .map(|message| message.id.as_str()),
        Some("telegram:1:9")
    );
    let compose = egui::Id::unique("thread-compose");
    assert!(
        harness.ctx.memory(|memory| memory.has_focus(compose)),
        "the reply gives the compose field the focus"
    );
}

/// Select from the menu starts the selection. A click on another bubble
/// adds it. Forward opens the chat picker, and a chat in it forwards both
/// messages in one command.
#[test]
fn selected_messages_forward_through_the_chat_picker() {
    let mut state = InboxUi::ready();
    for message in [
        chat_message("telegram:1:8", "First line", 1_790_299_000),
        chat_message("telegram:1:9", "Second line", 1_790_300_000),
    ] {
        state
            .snapshot
            .apply(AdapterEvent::MessageReceived { message });
    }
    let mut harness = harness(state);
    harness.run();

    harness
        .get_by_role_and_label(egui::accesskit::Role::Pane, "First line")
        .click_secondary();
    harness.run();
    assert!(harness.query_by_label("Forward…").is_some());
    harness.get_by_label("Select").click();
    harness.run();
    assert!(harness.query_by_label("1 selected").is_some());

    harness
        .get_by_role_and_label(egui::accesskit::Role::CheckBox, "Select: Second line")
        .click();
    harness.run();
    assert!(harness.query_by_label("2 selected").is_some());

    harness.get_by_label("Forward…").click();
    harness.run();
    assert!(harness.query_by_label("Forward 2 messages").is_some());
    harness
        .get_by_role_and_label(egui::accesskit::Role::Button, "Forward to Bob")
        .click();
    harness.run();

    let commands = harness.state_mut().snapshot.take_commands();
    assert!(
        commands.contains(&thinwire_protocol::AdapterCommand::ForwardMessages {
            protocol: ProtocolId::Telegram,
            from_conversation_id: "telegram:1".into(),
            message_ids: vec!["telegram:1:8".into(), "telegram:1:9".into()],
            to_conversation_id: "telegram:2".into(),
            to_topic: thinwire_protocol::ForwardTopic::Chat,
        }),
        "{commands:?}"
    );
    assert!(harness.query_by_label("Forward 2 messages").is_none());
    assert!(harness.query_by_label("2 selected").is_none());
}

/// A chat with topics opens its topics in the picker. Each chat row has
/// its picture. "New topic" makes a topic and forwards into it.
#[test]
fn a_forward_to_a_forum_offers_its_topics_and_a_new_one() {
    use thinwire_protocol::{ChatTopic, ForwardTopic, MessageTopic};

    let mut state = InboxUi::ready();
    state.snapshot.apply(AdapterEvent::MessageReceived {
        message: chat_message("telegram:1:8", "First line", 1_790_299_000),
    });
    let mut forum = telegram_chat(9, "Camp forum", 30);
    forum.has_topics = true;
    forum.is_group = true;
    state.snapshot.apply(AdapterEvent::ConversationUpsert {
        conversation: forum,
    });
    state.snapshot.apply(AdapterEvent::TopicUpsert {
        topic: ChatTopic {
            protocol: ProtocolId::Telegram,
            conversation_id: "telegram:9".into(),
            topic: MessageTopic::Forum(3),
            name: "Food".into(),
            unread: 0,
            last_at: 1,
            general: false,
            hidden: false,
            closed: false,
            muted: false,
        },
    });
    let mut harness = harness(state);
    harness.run();

    harness
        .get_by_role_and_label(egui::accesskit::Role::Pane, "First line")
        .click_secondary();
    harness.run();
    harness.get_by_label("Forward…").click();
    harness.run();
    harness
        .get_by_role_and_label(egui::accesskit::Role::Button, "Forward to Camp forum")
        .click();
    harness.run();
    assert!(
        harness
            .query_by_role_and_label(egui::accesskit::Role::Button, "Forward to Food")
            .is_some()
    );
    assert!(
        harness
            .state_mut()
            .snapshot
            .take_commands()
            .iter()
            .all(|command| !matches!(
                command,
                thinwire_protocol::AdapterCommand::ForwardMessages { .. }
            )),
        "a chat with topics sends nothing yet"
    );

    harness
        .get_by_role_and_label(egui::accesskit::Role::TextInput, "New topic name")
        .click();
    harness.run();
    harness
        .get_by_role_and_label(egui::accesskit::Role::TextInput, "New topic name")
        .type_text("Plans");
    harness.run();
    harness.get_by_label("Create").click();
    harness.run();

    let commands = harness.state_mut().snapshot.take_commands();
    assert!(
        commands.contains(&thinwire_protocol::AdapterCommand::ForwardMessages {
            protocol: ProtocolId::Telegram,
            from_conversation_id: "telegram:1".into(),
            message_ids: vec!["telegram:1:8".into()],
            to_conversation_id: "telegram:9".into(),
            to_topic: ForwardTopic::New("Plans".into()),
        }),
        "{commands:?}"
    );
    assert!(harness.query_by_label("Forward message").is_none());
}

/// A person who types in the open chat shows over the compose field. A
/// screen reader reads the line when it changes. Settings turns off the
/// typing state of the user (#510).
#[test]
fn a_person_who_types_shows_over_the_compose_field() {
    let mut state = InboxUi::ready();
    assert_eq!(
        state.snapshot.pane.conversation.as_deref(),
        Some("telegram:1")
    );
    for (chat, name) in [("telegram:1", "Ada"), ("telegram:2", "Bob")] {
        state.snapshot.apply(AdapterEvent::Typing {
            protocol: ProtocolId::Telegram,
            conversation_id: chat.into(),
            topic: None,
            sender_id: thinwire_protocol::UserId::new(name),
            typing: true,
        });
    }
    let mut harness = harness(state);
    harness.run();
    let line = harness.get_by_label("Ada is typing…");
    assert_eq!(atspi_name(&line).as_deref(), Some("Ada is typing…"));
    assert_eq!(line.accesskit_node().live(), egui::accesskit::Live::Polite);
    assert!(
        harness.query_by_label("Bob is typing…").is_none(),
        "another chat"
    );

    assert!(harness.state().settings.send_typing());
    harness.get_by_label("Settings").click();
    harness.run();
    harness.get_by_label("Show others when I type").click();
    harness.run();
    assert!(!harness.state().settings.send_typing());
}

/// A click on a choice in the Settings menu keeps the menu open, so the
/// user can change more than one value. A click outside, Esc, and the
/// Settings button close it.
#[test]
fn a_choice_keeps_the_settings_menu_open() {
    fn is_open(harness: &Harness<'_, InboxUi>) -> bool {
        harness.query_by_label("Show others when I type").is_some()
    }
    let mut state = InboxUi::ready();
    state.settings = Settings::in_memory();
    let mut harness = harness(state);
    harness.run();
    harness.get_by_label("Settings").click();
    harness.run();
    assert!(is_open(&harness));

    let mut clicks = vec![
        "Dark",
        "Show others when I type",
        "Hide message text",
        "One color for each person",
        "Always",
        "Let the CLI and MCP read chats",
    ];
    // The switch of the unread count (#513) is there only on an OS that
    // has a badge.
    if thinwire_notify::BadgeCount::SUPPORTED {
        clicks.push("Show unread count on the app icon");
    }
    for label in &clicks {
        harness.get_by_label(label).click();
        harness.run();
        assert!(is_open(&harness), "{label} closed the menu");
    }
    let settings = &harness.state().settings;
    assert!(!settings.send_typing());
    assert!(settings.person_colors());
    assert!(settings.local_control());
    assert_eq!(
        settings.media_download(),
        thinwire_core::MediaDownload::Always
    );
    assert_eq!(
        settings.unread_badge(),
        !thinwire_notify::BadgeCount::SUPPORTED
    );
    harness.get_by_label("Me and others").click();
    harness.run();
    assert!(!harness.state().settings.person_colors());

    harness.key_press(egui::Key::Escape);
    harness.run();
    assert!(!is_open(&harness), "Esc closes the menu");
    harness.get_by_label("Settings").click();
    harness.run();
    assert!(is_open(&harness));
    harness.get_by_label("Settings").click();
    harness.run();
    assert!(!is_open(&harness), "the button closes the menu");
    harness.get_by_label("Settings").click();
    harness.run();
    harness
        .get_by_role(egui::accesskit::Role::MultilineTextInput)
        .click();
    harness.run();
    assert!(!is_open(&harness), "a click outside closes the menu");
}

/// A click on the picture in the thread header shows the details of the
/// chat. The box mutes the chat in thinwire. Esc and Close close it.
#[test]
fn the_header_picture_opens_the_chat_details() {
    let mut state = InboxUi::ready();
    state.snapshot.select_conversation("telegram:1".into());
    let mut harness = harness(state);
    harness.run_steps(3);
    assert!(harness.query_by_label("Mute in thinwire").is_none());
    harness.get_by_label("Chat details").click();
    harness.run_steps(3);
    harness.get_by_label("Person · Telegram");
    harness.get_by_label("Notifications are on.");
    harness.get_by_label("Mute in thinwire").click();
    harness.run_steps(3);
    harness.run_steps(3);
    harness.get_by_label("Muted in thinwire.");
    harness.key_press(egui::Key::Escape);
    harness.run_steps(3);
    assert!(harness.query_by_label("Mute in thinwire").is_none());

    harness.get_by_label("Chat details").click();
    harness.run_steps(3);
    harness.get_by_label("Close").click();
    harness.run_steps(3);
    assert!(harness.query_by_label("Mute in thinwire").is_none());
}

/// The name of a node as a Linux screen reader reads it: AT-SPI takes the
/// name of a `Label` from its value.
fn atspi_name(node: &egui_kittest::Node<'_>) -> Option<String> {
    if node.accesskit_node().role() == egui::accesskit::Role::Label {
        node.accesskit_node().value()
    } else {
        node.accesskit_node().label()
    }
}

/// Each text field has a name, not only a placeholder. A screen reader and
/// an automation tool find the search field by its name and set its text
/// with the AccessKit SetValue action.
#[test]
fn text_fields_have_names_and_take_a_set_value() {
    let mut harness = harness(InboxUi::ready());
    harness.run();
    let search = harness.get_by_role_and_label(egui::accesskit::Role::TextInput, "Search chats");
    assert_eq!(atspi_name(&search).as_deref(), Some("Search chats"));
    search.set_text_value_accesskit("bo");
    harness.run();
    assert_eq!(harness.state_mut().snapshot.pane.search, "bo");

    let compose =
        harness.get_by_role_and_label(egui::accesskit::Role::MultilineTextInput, "Message");
    assert_eq!(atspi_name(&compose).as_deref(), Some("Message"));
}

/// A chat row is one click target. Its title, time, and preview are plain
/// text, so a click on them goes to the row.
#[test]
fn a_chat_row_is_one_click_target() {
    let mut harness = harness(InboxUi::ready());
    harness.run();
    let clickable: Vec<String> = harness
        .query_all(By::new().predicate(|node| {
            node.data().supports_action(egui::accesskit::Action::Click)
                && node.label().is_some_and(|label| label.contains("Ada"))
        }))
        .filter_map(|node| node.accesskit_node().label())
        .collect();
    assert_eq!(clickable, ["Ada"], "only the row takes the click");
    let preview = harness.get_by_role_and_label(egui::accesskit::Role::Label, "seen from Ada");
    assert!(
        !preview
            .accesskit_node()
            .data()
            .supports_action(egui::accesskit::Action::Click)
    );
}

/// The name of a bubble says, in words, what its painted marks say: edited,
/// and the delivery of an own message. A message of another person has no
/// delivery word.
#[test]
fn a_bubble_name_has_the_status_in_words() {
    let mut state = InboxUi::ready();
    let theirs = chat_message("telegram:1:7", "Their words", 1_790_299_000);
    let mut read = outgoing_row(8, "Read words", Delivery::Read);
    read.edited = true;
    for message in [
        theirs,
        read,
        outgoing_row(9, "Pending words", Delivery::Pending),
        outgoing_row(10, "Failed words", Delivery::Failed),
    ] {
        state
            .snapshot
            .apply(AdapterEvent::MessageReceived { message });
    }
    let mut harness = harness(state);
    harness.run();
    for name in [
        "Their words",
        "Read words (edited, read)",
        "Pending words (sending)",
        "Failed words (not sent)",
    ] {
        let pane = harness.get_by_role_and_label(egui::accesskit::Role::Pane, name);
        assert_eq!(atspi_name(&pane).as_deref(), Some(name));
    }
}

#[test]
fn older_rows_keep_message_text_inside_the_bubble() {
    let mut state = InboxUi::ready();
    state.snapshot.apply(AdapterEvent::MessageReceived {
        message: chat_message(
            "telegram:1:new",
            "Hello from the latest row in this chat",
            1_790_300_000,
        ),
    });
    let mut harness = harness(state);
    harness.run();
    harness
        .state_mut()
        .snapshot
        .apply(AdapterEvent::MessageReceived {
            message: chat_message(
                "telegram:1:old",
                "Older line that must stay wide inside the bubble",
                1_790_200_000,
            ),
        });
    harness.step();
    harness.step();
    for (body, id) in [
        (
            "Hello from the latest row in this chat",
            "Hello from the latest row in this chat",
        ),
        (
            "Older line that must stay wide inside the bubble",
            "Older line that must stay wide inside the bubble",
        ),
    ] {
        let text = harness.get_by_role_and_label(egui::accesskit::Role::Label, body);
        let bubble = harness.get_by_role_and_label(egui::accesskit::Role::Pane, id);
        let text_rect = text.rect();
        let bubble_rect = bubble.rect();
        assert!(
            bubble_rect.contains_rect(text_rect),
            "{body} sits outside its bubble"
        );
        assert!(
            text_rect.width() > 24.0,
            "{body} wraps wider than one letter"
        );
    }
}

#[test]
fn a_wrapped_message_keeps_the_time_on_the_bottom() {
    let body = "Can you also bring the small stove? Ours has a broken valve, and the shop only has the big one until next week, which does not fit in the car.";
    let mut state = InboxUi::ready();
    state.snapshot.apply(AdapterEvent::MessageReceived {
        message: chat_message("telegram:1:wrap", body, 1_790_300_000),
    });
    let mut harness = harness(state);
    harness.run();
    let text = harness.get_by_role_and_label(egui::accesskit::Role::Label, body);
    let bubble = bubble_rect(&harness, body);
    let time = time_in(&harness, bubble, body);
    let gap = (time.bottom() - text.rect().bottom()).abs();
    assert!(gap < 6.0, "the time sits on the last line, gap {gap}");
    assert!(
        bubble.right() - time.right() < 20.0,
        "the time is at the right end of the bubble"
    );
}

/// An own bubble is as wide as its text, not as wide as the largest bubble.
/// A text that leaves no room for the time has the time on its own line.
#[test]
fn a_bubble_is_as_wide_as_its_content() {
    let mut state = InboxUi::ready();
    for (id, body) in [
        ("telegram:1:a", "Ok"),
        (
            "telegram:1:b",
            "A much longer line that needs more of the width",
        ),
    ] {
        let mut message = chat_message(id, body, 1_790_300_000);
        message.outbound = true;
        state
            .snapshot
            .apply(AdapterEvent::MessageReceived { message });
    }
    let mut harness = harness(state);
    harness.run();
    let short = bubble_rect(&harness, "Ok (sent)");
    let long = bubble_rect(
        &harness,
        "A much longer line that needs more of the width (sent)",
    );
    assert!(short.width() < 140.0, "a short bubble, {}", short.width());
    assert!(short.width() < long.width());
    assert!(
        (short.right() - long.right()).abs() < 1.0,
        "own bubbles share the right edge"
    );
}

#[test]
fn a_pending_message_keeps_the_time_and_sending_on_the_last_line() {
    let body = "On my way with the long note that wraps onto another line in this thread, and then some more.";
    let mut message = chat_message("telegram:1:pend", body, 1_790_300_000);
    message.outbound = true;
    message.delivery = Delivery::Pending;
    let mut state = InboxUi::ready();
    state
        .snapshot
        .apply(AdapterEvent::MessageReceived { message });
    let mut harness = harness(state);
    harness.run();
    let text = harness.get_by_role_and_label(egui::accesskit::Role::Label, body);
    let bubble = bubble_rect(&harness, &format!("{body} (sending)"));
    let time = time_in(&harness, bubble, body);
    let gap = (time.bottom() - text.rect().bottom()).abs();
    assert!(gap < 6.0, "the time stays on the last line, gap {gap}");
    assert!(bubble.contains_rect(time));
    let sending = harness.get_by_role_and_label(egui::accesskit::Role::Label, "Sending…");
    assert!(
        bubble.contains_rect(sending.rect()) && sending.rect().left() > time.left(),
        "Sending… sits after the time"
    );
    let sending_gap = (sending.rect().bottom() - text.rect().bottom()).abs();
    assert!(
        sending_gap < 6.0,
        "Sending… shares the time line, gap {sending_gap}"
    );
}

/// Defensive marks. The succeeded object here is still pending. `td_api.tl`
/// describes that message as sent (`sending_state` null). The glyphs and
/// the Retry button are what this test checks.
#[test]
fn outgoing_telegram_marks_follow_send_read_and_failure() {
    let server = 1_048_576_i64;
    let build = harness;
    let mut state = InboxUi::ready();
    state.snapshot.apply(AdapterEvent::MessageReceived {
        message: outgoing_row(100, "outbox-line", Delivery::Pending),
    });
    let mut harness = build(state);
    harness.run();
    harness.get_by_role_and_label(egui::accesskit::Role::Label, "Sending…");
    assert_eq!(label_count(&harness, "outbox-line"), 1);

    let delivery = outgoing_delivery(
        OutgoingUpdate::Succeeded,
        Delivery::Pending,
        true,
        server,
        0,
    );
    harness
        .state_mut()
        .snapshot
        .apply(AdapterEvent::MessageReplaced {
            protocol: ProtocolId::Telegram,
            conversation_id: "telegram:1".into(),
            old_id: "telegram:1:100".into(),
            message: outgoing_row(server, "outbox-line", delivery),
        });
    harness.run();
    assert!(harness.query_by_label("Sending…").is_none());
    assert_mark(&harness, "Sent");
    assert_eq!(label_count(&harness, "outbox-line"), 1);

    harness
        .state_mut()
        .snapshot
        .apply(AdapterEvent::OutboxRead {
            protocol: ProtocolId::Telegram,
            conversation_id: "telegram:1".into(),
            last_read_message_id: server,
        });
    harness.run();
    assert_mark(&harness, "Read");
    assert!(access_name_count(&harness, "Sent") == 0);
    assert_eq!(label_count(&harness, "outbox-line"), 1);

    let mut failed = InboxUi::ready();
    failed.snapshot.apply(AdapterEvent::MessageReceived {
        message: outgoing_row(100, "failed-line", Delivery::Pending),
    });
    let failed_delivery =
        outgoing_delivery(OutgoingUpdate::Failed, Delivery::Pending, true, 101, 0);
    failed.snapshot.apply(AdapterEvent::MessageReplaced {
        protocol: ProtocolId::Telegram,
        conversation_id: "telegram:1".into(),
        old_id: "telegram:1:100".into(),
        message: outgoing_row(101, "failed-line", failed_delivery),
    });
    let mut harness = build(failed);
    harness.run();
    harness.get_by_role_and_label(egui::accesskit::Role::Label, "Not sent.");
    harness
        .get_by_role_and_label(egui::accesskit::Role::Button, "Retry")
        .click();
    // A send in flight shows the busy spinner, so `run` does not settle.
    // The click frame applies Retry after the bubble is painted. The next
    // frame shows "Sending…".
    harness.step();
    harness.step();
    assert_eq!(
        harness.state().snapshot.selected_messages()[0].delivery,
        Delivery::Pending
    );
    assert!(
        harness
            .state_mut()
            .snapshot
            .take_commands()
            .iter()
            .any(|command| matches!(
                command,
                thinwire_protocol::AdapterCommand::ResendMessage { message_id, .. }
                    if message_id == "telegram:1:101"
            ))
    );
    // The bubble says Sending…. The status line does not repeat it.
    assert_eq!(label_count(&harness, "Sending…"), 1);
}

/// The access name of a delivery mark. A `Role::Label` stores its spoken
/// name in the accesskit label and the glyph in the value. `By::label`
/// reads the value, so this query reads the label.
fn access_name_count(harness: &Harness<'_, InboxUi>, name: &str) -> usize {
    harness
        .query_all(By::new().predicate({
            let name = name.to_owned();
            move |node| node.label().as_deref() == Some(name.as_str())
        }))
        .count()
}

/// The delivery mark reads as the word `name`, also on Linux, where AT-SPI
/// takes the name of a label from its value. The painted glyph is not a word.
fn assert_mark(harness: &Harness<'_, InboxUi>, name: &str) {
    let nodes: Vec<_> = harness
        .query_all(By::new().predicate({
            let name = name.to_owned();
            move |node| node.label().as_deref() == Some(name.as_str())
        }))
        .collect();
    assert_eq!(nodes.len(), 1, "{name}");
    assert_eq!(
        nodes[0].accesskit_node().value().as_deref(),
        Some(name),
        "AT-SPI reads the value of {name}"
    );
}

fn label_count(harness: &Harness<'_, InboxUi>, label: &str) -> usize {
    harness
        .query_all(By::new().role(egui::accesskit::Role::Label).label(label))
        .count()
}

fn outgoing_row(id: i64, body: &str, delivery: Delivery) -> ChatMessage {
    let mut message = chat_message(&format!("telegram:1:{id}"), body, 1_790_300_000);
    message.sender_id = None;
    message.outbound = true;
    message.delivery = delivery;
    message
}

#[test]
fn a_group_run_names_the_sender_on_every_message() {
    let mut state = InboxUi::ready();
    let mut conversation = telegram_chat(1, "Book club", 10);
    conversation.is_group = true;
    state
        .snapshot
        .apply(AdapterEvent::ConversationUpsert { conversation });
    for (id, body) in [
        ("telegram:1:a", "First line from Nora"),
        ("telegram:1:b", "Second line from Nora"),
    ] {
        let mut message = chat_message(id, body, 1_790_300_000);
        message.sender_id = Some(thinwire_protocol::UserId::new("Nora"));
        state
            .snapshot
            .apply(AdapterEvent::MessageReceived { message });
    }
    let mut harness = harness(state);
    harness.run();
    for body in ["First line from Nora", "Second line from Nora"] {
        let spoken = harness
            .query_all(By::new().predicate({
                let body = body.to_owned();
                move |node| {
                    if node.is_hidden() || node.role() == egui::accesskit::Role::TextRun {
                        return false;
                    }
                    let Some(label) = node.label() else {
                        return false;
                    };
                    label.contains("Nora") && label.contains(&body)
                }
            }))
            .count();
        assert_eq!(spoken, 1, "a screen reader reads {body} once");
        let painted = harness.get_by_role_and_label(egui::accesskit::Role::Label, body);
        assert!(
            painted.accesskit_node().is_hidden(),
            "the painted body stays out of the screen reader tree"
        );
        let text = painted.rect();
        let beside = |node: &egui_kittest::Node<'_>| {
            node.rect().left() >= text.right() - 2.0
                && (node.rect().center().y - text.center().y).abs() < 24.0
        };
        let side_labels = harness
            .query_all(By::new().role(egui::accesskit::Role::Label))
            .filter(|node| beside(node))
            .count();
        let hidden_side = harness
            .query_all(By::new().role(egui::accesskit::Role::Label))
            .filter(|node| beside(node) && node.accesskit_node().is_hidden())
            .count();
        assert!(side_labels > 0, "the time is painted beside {body}");
        assert_eq!(
            hidden_side, side_labels,
            "the time stays out of the spoken name"
        );
        let selectable = harness
            .query_all(By::new().role(egui::accesskit::Role::TextRun).predicate({
                let body = body.to_owned();
                move |node| {
                    !node.is_hidden()
                        && node
                            .value()
                            .is_some_and(|value| !value.is_empty() && body.contains(value.as_str()))
                }
            }))
            .count();
        assert!(selectable >= 1, "assistive tech can select part of {body}");
    }
    let sender_headers = harness
        .query_all(By::new().role(egui::accesskit::Role::Label).label("Nora"))
        .count();
    let hidden_headers = harness
        .query_all(By::new().role(egui::accesskit::Role::Label).label("Nora"))
        .filter(|node| node.accesskit_node().is_hidden())
        .count();
    assert!(sender_headers > 0, "the group header is painted");
    assert_eq!(
        hidden_headers, sender_headers,
        "the group header stays out of the spoken name"
    );
}

#[test]
fn an_accesskit_selection_reaches_the_bubble() {
    let body = "Hello from the selectable bubble";
    let mut state = InboxUi::ready();
    state.snapshot.apply(AdapterEvent::MessageReceived {
        message: chat_message("telegram:1:select", body, 1_790_300_000),
    });
    let mut harness = harness(state);
    harness.run();
    let run = harness
        .query_all(By::new().role(egui::accesskit::Role::TextRun))
        .find(|node| {
            !node.accesskit_node().is_hidden()
                && node
                    .value()
                    .is_some_and(|value| !value.is_empty() && body.contains(value.as_str()))
        })
        .expect("text run");
    run.click();
    harness.step();
    let pane = harness.get(By::new().role(egui::accesskit::Role::Pane).predicate({
        let body = body.to_owned();
        move |node| !node.is_hidden() && node.label().is_some_and(|label| label.contains(&body))
    }));
    let run = harness
        .query_all(By::new().role(egui::accesskit::Role::TextRun))
        .find(|node| {
            !node.accesskit_node().is_hidden()
                && node
                    .value()
                    .is_some_and(|value| !value.is_empty() && body.contains(value.as_str()))
        })
        .expect("text run");
    let (target_node, target_tree) = pane.accesskit_node().locate();
    let (run_node, _) = run.accesskit_node().locate();
    harness.event(egui::Event::AccessKitActionRequest(
        egui::accesskit::ActionRequest {
            action: egui::accesskit::Action::SetTextSelection,
            target_node,
            target_tree,
            data: Some(egui::accesskit::ActionData::SetTextSelection(
                egui::accesskit::TextSelection {
                    anchor: egui::accesskit::TextPosition {
                        node: run_node,
                        character_index: 0,
                    },
                    focus: egui::accesskit::TextPosition {
                        node: run_node,
                        character_index: 5,
                    },
                },
            )),
        },
    ));
    harness.step();
    let pane = harness.get(By::new().role(egui::accesskit::Role::Pane).predicate({
        let body = body.to_owned();
        move |node| !node.is_hidden() && node.label().is_some_and(|label| label.contains(&body))
    }));
    let node = pane.accesskit_node();
    let selection = node
        .raw_text_selection()
        .expect("the pane reports a selection");
    assert_eq!(selection.anchor.character_index, 0);
    assert_eq!(selection.focus.character_index, 5);
}

/// The open-link dialog takes a click of the pointer: its dim layer is
/// under it. A click on Cancel closes it.
#[test]
fn a_pointer_click_on_cancel_closes_the_open_link_dialog() {
    let mut harness = harness(InboxUi::ready());
    harness.run();
    super::links::remember_confirm(&harness.ctx, "https://example.org/page", "A page");
    harness.run_steps(3);
    let cancel = harness.get_by_label("Cancel").rect().center();
    click_at(&mut harness, cancel);
    harness.run_steps(2);
    assert!(
        harness.query_by_label("Cancel").is_none(),
        "the dialog is closed"
    );
}

/// A click on a mention opens the one-to-one chat of that person. A
/// mention with no known chat does nothing.
#[test]
fn a_click_on_a_mention_opens_the_chat_of_that_person() {
    let mut state = InboxUi::ready();
    let mut known = chat_message("telegram:1:known", "@Bob hello there", 1_790_300_000);
    known.links = vec![MessageLink::mention(0, 4, Some("telegram:2".into()))];
    let mut unknown = chat_message("telegram:1:unknown", "@Cy hello there", 1_790_300_100);
    unknown.links = vec![MessageLink::mention(0, 3, None)];
    for message in [unknown, known] {
        state
            .snapshot
            .apply(AdapterEvent::MessageReceived { message });
    }
    let mut harness = harness(state);
    harness.run();
    let run_of = |harness: &Harness<'static, InboxUi>, body: &str| {
        harness
            .query_all(By::new().role(egui::accesskit::Role::TextRun))
            .find(|node| {
                !node.accesskit_node().is_hidden()
                    && node.value().is_some_and(|value| value.starts_with(body))
            })
            .map(|node| node.rect())
            .expect("text run")
    };
    let cy = run_of(&harness, "@Cy");
    click_at(&mut harness, egui::pos2(cy.left() + 6.0, cy.center().y));
    assert_eq!(harness.state().selects, 0, "no chat for this mention");
    assert_eq!(
        harness.state().snapshot.pane.conversation.as_deref(),
        Some("telegram:1")
    );
    let bob = run_of(&harness, "@Bob");
    click_at(&mut harness, egui::pos2(bob.left() + 6.0, bob.center().y));
    assert_eq!(harness.state().selects, 1);
    assert_eq!(
        harness.state().snapshot.pane.conversation.as_deref(),
        Some("telegram:2")
    );
}

/// A blocked scheme stays in the bubble as text. The user can select it and copy it.
#[test]
fn a_blocked_scheme_stays_selectable_text() {
    let parts = [
        "file:///etc/passwd",
        "javascript:alert(1)",
        "smb://server/share",
        "custom://open",
    ];
    let body = parts.join(" ");
    let mut links = Vec::new();
    let mut offset = 0usize;
    for (index, part) in parts.iter().enumerate() {
        links.push(MessageLink::web(offset, offset + part.len(), *part));
        offset += part.len();
        if index + 1 != parts.len() {
            offset += 1;
        }
    }
    let mut message = chat_message("telegram:1:blocked", &body, 1_790_300_000);
    message.links = links;
    let mut state = InboxUi::ready();
    state
        .snapshot
        .apply(AdapterEvent::MessageReceived { message });
    let mut harness = harness(state);
    harness.run();
    let _pane = harness.get(By::new().role(egui::accesskit::Role::Pane).predicate({
        let body = body.clone();
        move |node| !node.is_hidden() && node.label().is_some_and(|label| label.contains(&body))
    }));
    let run = harness
        .query_all(By::new().role(egui::accesskit::Role::TextRun))
        .find(|node| {
            !node.accesskit_node().is_hidden()
                && node
                    .value()
                    .is_some_and(|value| !value.is_empty() && body.contains(value.as_str()))
        })
        .expect("text run");
    run.click();
    harness.step();
    let pane = harness.get(By::new().role(egui::accesskit::Role::Pane).predicate({
        let body = body.clone();
        move |node| !node.is_hidden() && node.label().is_some_and(|label| label.contains(&body))
    }));
    let (target_node, target_tree) = pane.accesskit_node().locate();
    let run = harness
        .query_all(By::new().role(egui::accesskit::Role::TextRun))
        .find(|node| {
            !node.accesskit_node().is_hidden()
                && node
                    .value()
                    .is_some_and(|value| !value.is_empty() && body.contains(value.as_str()))
        })
        .expect("text run");
    let (run_node, _) = run.accesskit_node().locate();
    harness.event(egui::Event::AccessKitActionRequest(
        egui::accesskit::ActionRequest {
            action: egui::accesskit::Action::SetTextSelection,
            target_node,
            target_tree,
            data: Some(egui::accesskit::ActionData::SetTextSelection(
                egui::accesskit::TextSelection {
                    anchor: egui::accesskit::TextPosition {
                        node: run_node,
                        character_index: 0,
                    },
                    focus: egui::accesskit::TextPosition {
                        node: run_node,
                        character_index: 5,
                    },
                },
            )),
        },
    ));
    harness.step();
    let pane = harness.get(By::new().role(egui::accesskit::Role::Pane).predicate({
        let body = body.clone();
        move |node| !node.is_hidden() && node.label().is_some_and(|label| label.contains(&body))
    }));
    let node = pane.accesskit_node();
    let selection = node
        .raw_text_selection()
        .expect("the blocked address can be selected");
    assert_eq!(selection.anchor.character_index, 0);
    assert_eq!(selection.focus.character_index, 5);
}

#[test]
fn a_bubble_names_the_message_once() {
    let body = "Hello from the only name on this bubble";
    let mut state = InboxUi::ready();
    state.snapshot.apply(AdapterEvent::MessageReceived {
        message: chat_message("telegram:1:once", body, 1_790_300_000),
    });
    let mut harness = harness(state);
    harness.run();
    let announced = harness
        .query_all(By::new().predicate({
            let body = body.to_owned();
            move |node| !node.is_hidden() && node_text_eq(node, &body)
        }))
        .count();
    assert_eq!(announced, 1, "a screen reader reads the message once");
    let painted = harness.get_by_role_and_label(egui::accesskit::Role::Label, body);
    assert!(
        painted.accesskit_node().is_hidden(),
        "the painted body stays out of the screen reader tree"
    );
}

fn node_text_eq(node: &egui_kittest::kittest::AccessKitNode<'_>, body: &str) -> bool {
    let text = if node.role() == egui::accesskit::Role::Label {
        node.value()
    } else {
        node.label()
    };
    text.as_deref() == Some(body)
}

#[test]
fn inbox_row_puts_the_title_left_and_the_badge_right() {
    let mut state = InboxUi::ready();
    let mut conversation = telegram_chat(1, "Zelda Title", 30);
    conversation.preview = "zelda preview line".into();
    conversation.unread = 4;
    conversation.last_at = 1_790_300_000;
    state
        .snapshot
        .apply(AdapterEvent::ConversationUpsert { conversation });
    let mut harness = harness(state);
    harness.run();
    let title = harness
        .get_all_by_role_and_label(egui::accesskit::Role::Label, "Zelda Title")
        .min_by(|left, right| left.rect().left().total_cmp(&right.rect().left()))
        .expect("inbox title");
    let preview = harness.get_by_role_and_label(egui::accesskit::Role::Label, "zelda preview line");
    let badge = harness
        .get_all_by_label("unread 4")
        .filter(|node| (node.rect().center().y - preview.rect().center().y).abs() < 24.0)
        .max_by(|left, right| left.rect().left().total_cmp(&right.rect().left()))
        .expect("unread badge");
    assert!(
        title.rect().left() <= preview.rect().left() + 2.0,
        "the title starts with the preview"
    );
    assert!(
        preview.rect().right() < badge.rect().left(),
        "the badge sits at the right of the preview"
    );
    assert!(
        title.rect().left() < badge.rect().left(),
        "the title stays left of the badge"
    );
}

#[test]
fn tab_then_two_arrows_land_on_row_3_and_enter_opens_it() {
    let mut state = InboxUi::ready();
    let mut conversation = telegram_chat(3, "Cara", 1);
    conversation.preview = "seen from Cara".into();
    state
        .snapshot
        .apply(AdapterEvent::ConversationUpsert { conversation });
    let mut harness = harness(state);
    harness.run();
    let mut tabbed = false;
    for _ in 0..40 {
        harness.key_press(egui::Key::Tab);
        harness.step();
        if harness.state().snapshot.pane.focused_row.as_deref() == Some("telegram:1") {
            tabbed = true;
            break;
        }
    }
    assert!(tabbed, "Tab reaches Ada");
    let ada = harness.get_by_role_and_label(egui::accesskit::Role::Button, "Ada");
    assert!(
        ada.accesskit_node().is_focused(),
        "widget focus is on the Tab row"
    );
    assert_eq!(
        harness.state().snapshot.pane.focused_row.as_deref(),
        Some("telegram:1"),
        "the highlight is on the Tab row"
    );
    harness.key_press(egui::Key::ArrowDown);
    harness.step();
    harness.key_press(egui::Key::ArrowDown);
    harness.step();
    assert_eq!(
        harness.state().snapshot.pane.focused_row.as_deref(),
        Some("telegram:3")
    );
    let cara = harness.get_by_role_and_label(egui::accesskit::Role::Button, "Cara");
    assert!(
        cara.accesskit_node().is_focused(),
        "widget focus is on row 3"
    );
    assert_eq!(
        harness.state().selects,
        0,
        "an arrow does not open the chat"
    );
    assert_eq!(
        harness.state().snapshot.pane.conversation.as_deref(),
        Some("telegram:1"),
        "an arrow leaves Ada open"
    );
    harness.state_mut().selects = 0;
    harness.key_press(egui::Key::Enter);
    harness.step();
    assert_eq!(harness.state().selects, 1, "Enter sends one open");
    assert_eq!(
        harness.state().snapshot.pane.conversation.as_deref(),
        Some("telegram:3")
    );
}

/// Top of the compose field: below the bottom edge of the message view.
fn compose_top(harness: &Harness<'_, InboxUi>) -> f32 {
    harness
        .get_by_role(egui::accesskit::Role::MultilineTextInput)
        .rect()
        .top()
}

/// The time in `bubble`: the first label on its last line that is not the
/// text `body`.
fn time_in(harness: &Harness<'_, InboxUi>, bubble: egui::Rect, body: &str) -> egui::Rect {
    harness
        .query_all(By::new().role(egui::accesskit::Role::Label))
        .filter(|node| node.accesskit_node().bounding_box().is_some())
        .filter(|node| {
            node.accesskit_node()
                .value()
                .is_none_or(|text| text != body)
        })
        .map(|node| node.rect())
        .filter(|rect| bubble.contains_rect(*rect))
        .max_by(|a, b| {
            (a.bottom().round(), -a.left())
                .partial_cmp(&(b.bottom().round(), -b.left()))
                .expect("finite")
        })
        .expect("time in the bubble")
}

fn bubble_rect(harness: &Harness<'_, InboxUi>, body: &str) -> egui::Rect {
    harness
        .get_by_role_and_label(egui::accesskit::Role::Pane, body)
        .rect()
}

/// A long chat sits at its newest message. A new message is in view after
/// one `run`: the thread asks for the next frame when `stick_to_bottom`
/// moves, not only at the idle tick. Scrolled up, a button jumps back.
#[test]
fn the_thread_follows_new_messages_and_jumps_back_to_the_newest() {
    let mut state = InboxUi::ready();
    for n in 0..40 {
        state.snapshot.apply(AdapterEvent::MessageReceived {
            message: chat_message(
                &format!("telegram:1:{n:02}"),
                &format!("Message number {n}"),
                1_790_000_000 + n * 60,
            ),
        });
    }
    let mut harness = harness(state);
    harness.run();
    let edge = compose_top(&harness);
    assert!(bubble_rect(&harness, "Message number 39").bottom() <= edge);
    assert!(
        harness.query_by_label("Jump to latest message").is_none(),
        "at the newest message there is no jump button"
    );

    harness
        .state_mut()
        .snapshot
        .apply(AdapterEvent::MessageReceived {
            message: chat_message("telegram:1:40", "Message number 40", 1_790_100_000),
        });
    harness.run();
    assert!(
        bubble_rect(&harness, "Message number 40").bottom() <= edge,
        "the new message is in view"
    );

    let thread = bubble_rect(&harness, "Message number 40");
    harness.hover_at(thread.center());
    harness.event(egui::Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        delta: egui::vec2(0.0, 5_000.0),
        phase: egui::TouchPhase::Move,
        modifiers: egui::Modifiers::NONE,
        source: egui::MouseWheelSource::Wheel,
    });
    // egui spreads a wheel step over several frames.
    harness.run_steps(12);
    harness.run();
    assert!(
        bubble_rect(&harness, "Message number 40").top() > edge,
        "scrolled up, the newest message is out of view"
    );
    harness
        .get_by_role_and_label(egui::accesskit::Role::Button, "Jump to latest message")
        .click();
    // The click, then egui's animated scroll to the newest message.
    harness.run_steps(6);
    harness.run();
    let newest = bubble_rect(&harness, "Message number 40");
    assert!(
        newest.bottom() <= edge && newest.top() < edge,
        "the jump shows the newest message: {newest:?}, edge {edge}"
    );
    assert!(
        harness.query_by_label("Jump to latest message").is_none(),
        "back at the newest message the button goes"
    );
}

fn row_top(harness: &Harness<'_, InboxUi>, title: &str) -> f32 {
    harness
        .get_by_role_and_label(egui::accesskit::Role::Button, title)
        .rect()
        .top()
}

fn row_rect(harness: &Harness<'_, InboxUi>, title: &str) -> egui::Rect {
    harness
        .get_by_role_and_label(egui::accesskit::Role::Button, title)
        .rect()
}

/// Bob is open. A message moves Ada to the top. Bob stays open, the composer
/// keeps its text and focus, and Ada shows the unread badge. At the top of
/// the list Ada appears there and Bob shifts down by one row.
#[test]
fn a_message_in_another_chat_keeps_the_open_chat_and_the_composer() {
    let mut state = InboxUi::ready();
    state.apply_hints = true;
    state.snapshot.select_conversation("telegram:2".into());
    assert!(state.snapshot.take_scroll_to_selected());
    assert!(state.snapshot.take_focus_compose());
    // Opening a chat loads its history. A spinner keeps requesting frames.
    state.snapshot.apply(AdapterEvent::HistoryLoaded {
        protocol: ProtocolId::Telegram,
        conversation_id: "telegram:2".into(),
        store_cursor: None,
    });
    // Bob starts above Ada, so her message has to move past him.
    let mut bob_row = telegram_chat(2, "Bob", 20);
    bob_row.preview = "seen from Bob".into();
    state.snapshot.apply(AdapterEvent::ConversationUpsert {
        conversation: bob_row,
    });
    let mut ada_row = telegram_chat(1, "Ada", 5);
    ada_row.preview = "seen from Ada".into();
    state.snapshot.apply(AdapterEvent::ConversationUpsert {
        conversation: ada_row,
    });
    assert!(!state.snapshot.wants_scroll_to_selected());
    state.snapshot.pane.compose = "draft for Bob".into();
    let mut harness = harness(state);
    harness.run();
    harness
        .ctx
        .memory_mut(|memory| memory.request_focus(egui::Id::unique("thread-compose")));
    harness.step();
    let compose = egui::Id::unique("thread-compose");
    assert!(
        harness.ctx.memory(|memory| memory.has_focus(compose)),
        "the composer has focus"
    );
    let ada_before = row_top(&harness, "Ada");
    let bob_before = row_top(&harness, "Bob");
    assert!(bob_before < ada_before, "Bob starts above Ada");
    let stride = ada_before - bob_before;

    let mut ada = telegram_chat(1, "Ada", 40);
    ada.unread = 2;
    ada.preview = "new from Ada".into();
    ada.last_at = 1_700_000_100;
    harness
        .state_mut()
        .snapshot
        .apply(AdapterEvent::ConversationUpsert { conversation: ada });
    assert_eq!(
        harness.state().snapshot.pane.conversation.as_deref(),
        Some("telegram:2")
    );
    assert_eq!(harness.state().snapshot.pane.compose, "draft for Bob");
    assert!(!harness.state().snapshot.wants_scroll_to_selected());
    assert!(!harness.state().snapshot.wants_focus_compose());
    harness.step();

    assert_eq!(
        harness.state().snapshot.pane.conversation.as_deref(),
        Some("telegram:2"),
        "Ada's message does not open Ada"
    );
    assert_eq!(harness.state().snapshot.pane.compose, "draft for Bob");
    assert!(
        harness.ctx.memory(|memory| memory.has_focus(compose)),
        "the composer keeps focus"
    );
    assert!(row_top(&harness, "Ada") < row_top(&harness, "Bob"));
    assert!(
        (row_top(&harness, "Ada") - bob_before).abs() < 2.0,
        "at the top, Ada takes the first row"
    );
    assert!(
        (row_top(&harness, "Bob") - bob_before - stride).abs() < 2.0,
        "Bob shifts down by one row"
    );
    assert!(
        harness.query_all_by_label("unread 2").next().is_some(),
        "Ada shows the unread badge"
    );
    harness.get_by_label("new from Ada");
}

/// Scrolled down, the row under the pointer stays on that screen line when
/// another chat jumps to the top.
#[test]
fn a_scrolled_inbox_keeps_the_row_under_the_pointer() {
    let mut state = InboxUi::ready();
    state.apply_hints = true;
    for n in 3_i64..=16 {
        // Below Ada (order 10) and Bob (order 5), so Ada stays the open top row.
        let mut conversation = telegram_chat(n, &format!("Row {n:02}"), 4 - n);
        conversation.preview = format!("seen from row {n}");
        state
            .snapshot
            .apply(AdapterEvent::ConversationUpsert { conversation });
    }
    state.snapshot.select_conversation("telegram:1".into());
    assert!(state.snapshot.take_scroll_to_selected());
    assert!(state.snapshot.take_focus_compose());
    state.snapshot.apply(AdapterEvent::HistoryLoaded {
        protocol: ProtocolId::Telegram,
        conversation_id: "telegram:1".into(),
        store_cursor: None,
    });
    state.snapshot.pane.compose = "draft for Ada".into();
    let mut harness = harness(state);
    harness.run();
    let start = row_top(&harness, "Ada");
    // The chat list is the middle column. Hover a row in that column.
    let inbox_point = row_rect(&harness, "Ada").center();
    harness.hover_at(inbox_point);
    harness.event(egui::Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        delta: egui::vec2(0.0, -180.0),
        phase: egui::TouchPhase::Move,
        modifiers: egui::Modifiers::NONE,
        source: egui::MouseWheelSource::Wheel,
    });
    harness.run_steps(12);
    harness.run();
    assert!(
        row_top(&harness, "Ada") < start - 40.0,
        "the list is scrolled down, Ada moved up off the top rows"
    );

    let held = row_rect(&harness, "Row 08");
    let point = held.center();
    harness.hover_at(point);
    harness.step();
    let held = row_rect(&harness, "Row 08");
    let point = held.center();
    assert!(
        held.contains(point),
        "the pointer rests on Row 08 before the reorder"
    );

    let mut jumped = telegram_chat(16, "Row 16", 500);
    jumped.unread = 1;
    jumped.preview = "new from row 16".into();
    harness
        .state_mut()
        .snapshot
        .apply(AdapterEvent::ConversationUpsert {
            conversation: jumped,
        });
    assert_eq!(
        harness.state().snapshot.pane.conversation.as_deref(),
        Some("telegram:1")
    );
    assert_eq!(harness.state().snapshot.pane.compose, "draft for Ada");
    assert!(!harness.state().snapshot.wants_scroll_to_selected());
    assert!(!harness.state().snapshot.wants_scroll_to_focused());
    harness.hover_at(point);
    harness.step();

    let after = row_rect(&harness, "Row 08");
    assert!(
        after.contains(point),
        "Row 08 stayed under the pointer: before {held:?}, after {after:?}, point {point:?}"
    );
    assert!((after.top() - held.top()).abs() < 2.0);
    assert_eq!(
        harness.state().snapshot.pane.conversation.as_deref(),
        Some("telegram:1")
    );
    assert_eq!(harness.state().snapshot.pane.compose, "draft for Ada");
}

/// The text that the last frame put on the clipboard.
fn copied(harness: &Harness<'_, InboxUi>) -> Option<String> {
    harness
        .output()
        .platform_output
        .commands
        .iter()
        .find_map(|command| match command {
            egui::OutputCommand::CopyText(text) => Some(text.clone()),
            _ => None,
        })
}

/// Type in the compose field. It has the focus after a click.
fn type_in_compose(harness: &mut Harness<'static, InboxUi>, text: &str) {
    harness
        .get_by_role_and_label(egui::accesskit::Role::MultilineTextInput, "Message")
        .click();
    harness.run();
    harness
        .get_by_role_and_label(egui::accesskit::Role::MultilineTextInput, "Message")
        .type_text(text);
    harness.run();
    assert_eq!(harness.state().snapshot.pane.compose, text);
}

/// Run the Edit items of the macOS menu bar in one frame, as the app does
/// in `raw_input_hook`.
fn menu_edit(
    harness: &mut Harness<'static, InboxUi>,
    commands: &[super::menu_bar::EditCommand],
    clipboard: &str,
) {
    super::menu_bar::push_edit_events(harness.input_mut(), commands, || {
        super::menu_bar::Clipboard::Text(clipboard.to_owned())
    });
    harness.step();
}

/// The Edit items of the macOS menu bar select, copy, cut, paste, undo,
/// and redo in the compose field (⌘A, ⌘C, ⌘X, ⌘V, ⌘Z, ⇧⌘Z).
#[test]
fn the_edit_menu_selects_copies_cuts_and_pastes_in_the_compose_field() {
    use super::menu_bar::EditCommand;

    let mut harness = harness(InboxUi::ready());
    harness.run();
    type_in_compose(&mut harness, "hello world");

    menu_edit(
        &mut harness,
        &[EditCommand::SelectAll, EditCommand::Copy],
        "",
    );
    assert_eq!(copied(&harness).as_deref(), Some("hello world"));
    assert_eq!(harness.state().snapshot.pane.compose, "hello world");

    menu_edit(&mut harness, &[EditCommand::Cut], "");
    assert_eq!(copied(&harness).as_deref(), Some("hello world"));
    harness.run();
    assert_eq!(harness.state().snapshot.pane.compose, "");

    menu_edit(&mut harness, &[EditCommand::Paste], "pasted\r\ntext");
    harness.run();
    assert_eq!(harness.state().snapshot.pane.compose, "pasted\ntext");

    menu_edit(&mut harness, &[EditCommand::Undo], "");
    harness.run();
    assert_eq!(harness.state().snapshot.pane.compose, "");
    menu_edit(&mut harness, &[EditCommand::Redo], "");
    harness.run();
    assert_eq!(harness.state().snapshot.pane.compose, "pasted\ntext");
}

/// Linux and Windows have no menu bar: egui-winit makes the events of
/// Ctrl-A, Ctrl-C, Ctrl-X, and Ctrl-V, and the compose field takes them.
#[test]
fn ctrl_keys_select_copy_cut_and_paste_in_the_compose_field() {
    let ctrl = egui::Modifiers::CTRL | egui::Modifiers::COMMAND;
    let mut harness = harness(InboxUi::ready());
    harness.run();
    type_in_compose(&mut harness, "one two");

    harness.key_press_modifiers(ctrl, egui::Key::A);
    harness.run();
    harness.event(egui::Event::Copy);
    harness.step();
    assert_eq!(copied(&harness).as_deref(), Some("one two"));

    harness.event(egui::Event::Cut);
    harness.step();
    assert_eq!(copied(&harness).as_deref(), Some("one two"));
    harness.run();
    assert_eq!(harness.state().snapshot.pane.compose, "");

    harness.event(egui::Event::Paste("three".into()));
    harness.run();
    assert_eq!(harness.state().snapshot.pane.compose, "three");
}

/// The open chat as a group with four other people. Nora has no handle.
fn group_with_members() -> InboxUi {
    let mut state = InboxUi::ready();
    let mut conversation = telegram_chat(1, "Ada", 10);
    conversation.is_group = true;
    state
        .snapshot
        .apply(AdapterEvent::ConversationUpsert { conversation });
    let member = |name: &str, handle: Option<&str>| thinwire_protocol::ChatMember {
        name: name.to_owned(),
        handle: handle.map(str::to_owned),
    };
    state.snapshot.apply(AdapterEvent::ChatMembers {
        protocol: ProtocolId::Telegram,
        conversation_id: "telegram:1".into(),
        members: vec![
            member("Ada Park", Some("ada_park")),
            member("Milo Chen", Some("milo")),
            member("Nora Silva", None),
            member("Noel Brandt", Some("noel_b")),
        ],
    });
    state.snapshot.take_commands();
    state
}

/// Type more text at the cursor of the compose field, with no click.
fn type_more(harness: &mut Harness<'static, InboxUi>, text: &str) {
    harness
        .get_by_role_and_label(egui::accesskit::Role::MultilineTextInput, "Message")
        .type_text(text);
    harness.run();
}

/// The names of the rows of the mention list, in order.
fn mention_rows(harness: &Harness<'static, InboxUi>) -> Vec<String> {
    harness
        .query_all(By::new().role(egui::accesskit::Role::Button))
        .filter_map(|node| node.accesskit_node().label())
        .filter(|label| label.starts_with("Mention "))
        .collect()
}

fn compose_has_focus(harness: &Harness<'static, InboxUi>) -> bool {
    harness
        .get_by_role_and_label(egui::accesskit::Role::MultilineTextInput, "Message")
        .is_focused()
}

/// "@" in the compose field of a group lists its people, and more typed
/// characters filter them. Tab puts the mention and one space in the text.
/// The focus stays in the field, and the cursor is after the space.
#[test]
fn an_at_sign_lists_the_people_and_tab_completes_the_name() {
    let mut harness = harness(group_with_members());
    harness.run();
    type_in_compose(&mut harness, "hi @");
    assert_eq!(
        mention_rows(&harness),
        [
            "Mention Ada Park",
            "Mention Milo Chen",
            "Mention Nora Silva",
            "Mention Noel Brandt"
        ]
    );
    type_more(&mut harness, "MI");
    assert_eq!(mention_rows(&harness), ["Mention Milo Chen"]);

    harness.key_press(egui::Key::Tab);
    harness.run();
    assert_eq!(harness.state().snapshot.pane.compose, "hi @milo ");
    assert!(mention_rows(&harness).is_empty());
    assert!(compose_has_focus(&harness), "Tab did not move the focus");
    type_more(&mut harness, "ok");
    assert_eq!(harness.state().snapshot.pane.compose, "hi @milo ok");
    assert_eq!(harness.state().sends, 0);
}

/// Down moves the highlight, and Enter completes the name of that row. It
/// does not send the message. With no list, Enter sends.
#[test]
fn enter_completes_the_highlighted_name_and_does_not_send() {
    let mut harness = harness(group_with_members());
    harness.run();
    type_in_compose(&mut harness, "@no");
    assert_eq!(
        mention_rows(&harness),
        ["Mention Nora Silva", "Mention Noel Brandt"]
    );
    harness.key_press(egui::Key::ArrowDown);
    harness.run();
    harness.key_press(egui::Key::Enter);
    harness.run();
    assert_eq!(harness.state().snapshot.pane.compose, "@noel_b ");
    assert_eq!(harness.state().sends, 0, "Enter completed the name");
    assert!(compose_has_focus(&harness));

    // Up from the first row goes to the last row.
    type_more(&mut harness, "@no");
    harness.key_press(egui::Key::ArrowUp);
    harness.run();
    harness.key_press(egui::Key::Enter);
    harness.run();
    assert_eq!(harness.state().snapshot.pane.compose, "@noel_b @noel_b ");
    assert_eq!(harness.state().sends, 0);

    harness.key_press(egui::Key::Enter);
    harness.run();
    assert_eq!(harness.state().sends, 1, "with no list, Enter sends");
}

/// Esc closes the list and keeps the text and the focus. The list stays
/// closed for that mention, and the next "@" opens it again.
#[test]
fn escape_closes_the_mention_list_and_keeps_the_text() {
    let mut harness = harness(group_with_members());
    harness.run();
    type_in_compose(&mut harness, "@a");
    assert!(!mention_rows(&harness).is_empty());

    harness.key_press(egui::Key::Escape);
    harness.run();
    assert!(mention_rows(&harness).is_empty());
    assert_eq!(harness.state().snapshot.pane.compose, "@a");
    assert!(compose_has_focus(&harness), "Esc kept the focus");

    type_more(&mut harness, "d");
    assert!(mention_rows(&harness).is_empty(), "closed for this mention");
    type_more(&mut harness, " @mil");
    assert_eq!(mention_rows(&harness), ["Mention Milo Chen"]);
}

/// A click on a row completes the name, and the compose field has the
/// focus again. A person with no handle is named.
#[test]
fn a_click_on_a_mention_row_completes_the_name() {
    let mut harness = harness(group_with_members());
    harness.run();
    type_in_compose(&mut harness, "@");
    harness
        .get_by_role_and_label(egui::accesskit::Role::Button, "Mention Nora Silva")
        .click();
    harness.run();
    assert_eq!(harness.state().snapshot.pane.compose, "@Nora Silva ");
    assert!(mention_rows(&harness).is_empty());
    assert!(compose_has_focus(&harness));
    type_more(&mut harness, "hi");
    assert_eq!(harness.state().snapshot.pane.compose, "@Nora Silva hi");
    assert_eq!(harness.state().sends, 0);
}

/// A chat with no member list has no mention list: "@" stays text and
/// Enter sends.
#[test]
fn a_chat_with_no_members_has_no_mention_list() {
    let mut harness = harness(InboxUi::ready());
    harness.run();
    type_in_compose(&mut harness, "@a");
    assert!(mention_rows(&harness).is_empty());
    harness.key_press(egui::Key::Enter);
    harness.run();
    assert_eq!(harness.state().sends, 1);
}

/// A press of the pointer on a row takes the focus away from the compose
/// field. The list stays for the release, the click completes the name,
/// and the field has the focus again.
#[test]
fn a_pointer_click_on_a_mention_row_completes_the_name() {
    let mut harness = harness(group_with_members());
    harness.run();
    type_in_compose(&mut harness, "hey @");
    let pos = row_rect(&harness, "Mention Milo Chen").center();
    harness.hover_at(pos);
    harness.run();
    for pressed in [true, false] {
        harness.event(egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        });
        harness.run();
    }
    assert_eq!(harness.state().snapshot.pane.compose, "hey @milo ");
    assert!(mention_rows(&harness).is_empty());
    assert!(compose_has_focus(&harness));
    type_more(&mut harness, "ok");
    assert_eq!(harness.state().snapshot.pane.compose, "hey @milo ok");
}

/// Put `text` in the search field of the core, let the wait of the request
/// end, and give back the number of the `SearchMessages` command.
fn search_messages(harness: &mut Harness<'static, InboxUi>, text: &str) -> u64 {
    use std::time::{Duration, Instant};
    let snapshot = &mut harness.state_mut().snapshot;
    snapshot.set_search(text.into());
    let now = Instant::now();
    snapshot.sync_message_search(now);
    snapshot.send_due_searches(now + Duration::from_secs(1));
    snapshot
        .take_commands()
        .into_iter()
        .find_map(|command| match command {
            thinwire_protocol::AdapterCommand::SearchMessages { request, .. } => Some(request),
            _ => None,
        })
        .expect("a search request")
}

/// #514: a search text shows the section "Messages" under the chats. It
/// says "Searching…" until the answer, then it has one row for each found
/// message, with a name for a screen reader. A click opens the chat and
/// the thread scrolls to the message.
#[test]
fn a_search_text_lists_the_found_messages_and_a_click_opens_the_chat() {
    use egui::accesskit::Role;
    use thinwire_protocol::FoundMessage;

    let mut state = InboxUi::ready();
    state.apply_hints = true;
    let mut harness = harness(state);
    harness.run();
    assert!(harness.query_by_label("Messages").is_none(), "no search");

    let request = search_messages(&mut harness, "tea");
    harness.run();
    harness.get_by_label("Messages");
    harness.get_by_label("Searching…");
    // No chat has the text in its name. The section still shows.
    harness.get_by_label("No chats match 'tea'.");

    let found = |chat: i64, id: i64, sender: &str, outbound: bool, text: &str| FoundMessage {
        sender_id: (!outbound).then(|| thinwire_protocol::UserId::new(sender)),
        conversation_id: format!("telegram:{chat}"),
        message_id: format!("telegram:{chat}:{id}"),
        topic: None,
        outbound,
        sent_at: 1_700_000_000,
        text: text.into(),
    };
    harness
        .state_mut()
        .snapshot
        .apply(AdapterEvent::MessagesFound {
            protocol: ProtocolId::Telegram,
            request,
            results: vec![
                found(2, 9, "Bob", false, "Tea at five?"),
                found(1, 4, "you", true, "More\ntea"),
            ],
        });
    harness.run();
    assert!(harness.query_by_label("Searching…").is_none());
    harness.get_by_role_and_label(Role::Button, "Message in Ada, You: More tea");
    harness
        .get_by_role_and_label(Role::Button, "Message in Bob, Tea at five?")
        .click();
    // The chat loads its first page: a spinner turns, so no `run`.
    harness.run_steps(3);
    assert_eq!(
        harness.state().snapshot.pane.conversation.as_deref(),
        Some("telegram:2"),
        "the click opens the chat of the message"
    );
    assert_eq!(
        harness.state().snapshot.pane.search,
        "tea",
        "the search stays"
    );
    // The first page of the chat has the message: the thread scrolls to it.
    let mut message = chat_message("telegram:2:9", "Tea at five?", 1_700_000_000);
    message.conversation_id = "telegram:2".into();
    let snapshot = &mut harness.state_mut().snapshot;
    snapshot.apply(AdapterEvent::MessageReceived { message });
    snapshot.apply(AdapterEvent::HistoryLoaded {
        protocol: ProtocolId::Telegram,
        conversation_id: "telegram:2".into(),
        store_cursor: None,
    });
    // The bubble glows for a time, so the frames do not settle at once.
    harness.run_steps(12);
    assert_eq!(harness.state().scrolled_to, ["telegram:2:9".to_owned()]);

    // A search with no message says so.
    let request = search_messages(&mut harness, "zzz");
    harness
        .state_mut()
        .snapshot
        .apply(AdapterEvent::MessagesFound {
            protocol: ProtocolId::Telegram,
            request,
            results: Vec::new(),
        });
    harness.run();
    harness.get_by_label("No messages found");
    // One character is not a search of messages.
    harness.state_mut().snapshot.set_search("z".into());
    harness
        .state_mut()
        .snapshot
        .sync_message_search(std::time::Instant::now());
    harness.run();
    assert!(harness.query_by_label("Messages").is_none());
}

/// Ctrl+F opens the in-chat find (#514, #535). The text asks the server
/// for the open chat only, the matches show under the header, and Enter
/// jumps to the next match without sending the draft. Esc closes it.
#[test]
fn ctrl_f_finds_in_the_open_chat_and_enter_jumps() {
    use std::time::{Duration, Instant};
    use thinwire_protocol::FoundMessage;

    let mut state = InboxUi::ready();
    state.apply_hints = true;
    let mut harness = harness(state);
    harness.run();
    assert!(
        harness
            .query_by_label(super::chat_find::FIELD_NAME)
            .is_none(),
        "no bar without Ctrl+F"
    );
    harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::F);
    harness.run();
    assert!(harness.state().snapshot.pane.find_open);
    harness
        .get_by_label(super::chat_find::FIELD_NAME)
        .type_text("tea");
    harness.run();
    assert_eq!(harness.state().snapshot.pane.chat_find, "tea");

    // The request goes to the open chat only.
    let snapshot = &mut harness.state_mut().snapshot;
    let now = Instant::now();
    snapshot.sync_message_search(now);
    snapshot.send_due_searches(now + Duration::from_secs(1));
    let request = snapshot
        .take_commands()
        .into_iter()
        .find_map(|command| match command {
            thinwire_protocol::AdapterCommand::SearchMessages {
                conversation_id,
                request,
                ..
            } => {
                assert_eq!(conversation_id.as_deref(), Some("telegram:1"));
                Some(request)
            }
            _ => None,
        })
        .expect("a search request for the open chat");
    snapshot.apply(AdapterEvent::MessagesFound {
        protocol: ProtocolId::Telegram,
        request,
        results: vec![FoundMessage {
            sender_id: Some(thinwire_protocol::UserId::new("Ada")),
            conversation_id: "telegram:1".into(),
            message_id: "telegram:1:4".into(),
            topic: None,
            outbound: false,
            sent_at: 1_700_000_000,
            text: "More tea".into(),
        }],
    });
    let message = chat_message("telegram:1:4", "More tea", 1_700_000_000);
    snapshot.apply(AdapterEvent::MessageReceived { message });
    snapshot.apply(AdapterEvent::HistoryLoaded {
        protocol: ProtocolId::Telegram,
        conversation_id: "telegram:1".into(),
        store_cursor: None,
    });
    harness.run();
    harness.get_by_label("1 match");

    // Enter in the field jumps to the match and sends nothing.
    harness.key_press(egui::Key::Enter);
    harness.run_steps(12);
    assert_eq!(harness.state().sends, 0, "Enter in the find sends nothing");
    assert_eq!(harness.state().scrolled_to, ["telegram:1:4".to_owned()]);
    // A second Enter still navigates: the field keeps its focus.
    harness.key_press(egui::Key::Enter);
    harness.run_steps(12);
    assert_eq!(
        harness.state().scrolled_to,
        ["telegram:1:4".to_owned(), "telegram:1:4".to_owned()]
    );

    // Esc closes the bar and clears the text.
    harness.key_press(egui::Key::Escape);
    harness.run();
    assert!(!harness.state().snapshot.pane.find_open);
    assert_eq!(harness.state().snapshot.pane.chat_find, "");
}

fn keyboard_button(
    text: &str,
    action: thinwire_protocol::ButtonAction,
) -> thinwire_protocol::KeyboardButton {
    thinwire_protocol::KeyboardButton {
        text: text.into(),
        action,
    }
}

/// A bot message with buttons: a callback button sends its data, the
/// answer of the bot shows over the compose field, and a double click on a
/// button does not start a reply.
#[test]
fn a_bot_button_under_a_message_asks_the_bot_and_shows_its_answer() {
    use thinwire_protocol::ButtonAction;
    let mut state = InboxUi::ready();
    let mut message = chat_message("telegram:1:9", "Which language?", 1_790_300_000);
    message.keyboard = Some(thinwire_protocol::MessageKeyboard {
        rows: vec![
            vec![
                keyboard_button(
                    "German",
                    ButtonAction::Callback {
                        data: "lang:de".into(),
                    },
                ),
                keyboard_button(
                    "English",
                    ButtonAction::Callback {
                        data: "lang:en".into(),
                    },
                ),
            ],
            vec![keyboard_button("Pay", ButtonAction::Unsupported)],
        ],
    });
    state
        .snapshot
        .apply(AdapterEvent::MessageReceived { message });
    state.snapshot.take_commands();
    let mut harness = harness(state);
    harness.run();
    harness
        .ctx
        .options_mut(|options| options.input_options.max_double_click_delay = 10.0);
    let german = harness
        .get_by_role_and_label(egui::accesskit::Role::Button, "German")
        .rect();
    pointer_click(&mut harness, german.center(), egui::PointerButton::Primary);
    // The pressed button shows a spinner, which repaints each frame.
    harness.run_steps(2);
    let press = thinwire_protocol::AdapterCommand::PressButton {
        protocol: ProtocolId::Telegram,
        conversation_id: "telegram:1".into(),
        message_id: "telegram:1:9".into(),
        data: "lang:de".into(),
    };
    assert_eq!(harness.state_mut().snapshot.take_commands(), vec![press]);
    assert_eq!(
        harness.state().snapshot.pressed_button(),
        Some(("telegram:1:9", "lang:de"))
    );
    // A second click on the same spot makes no double click on the line.
    pointer_click(&mut harness, german.center(), egui::PointerButton::Primary);
    harness.run_steps(2);
    assert!(harness.state().snapshot.reply_target().is_none());
    // A button that the app cannot do is off.
    assert!(
        harness
            .get_by_role_and_label(egui::accesskit::Role::Button, "Pay")
            .accesskit_node()
            .is_disabled()
    );
    harness
        .state_mut()
        .snapshot
        .apply(AdapterEvent::ButtonAnswer {
            protocol: ProtocolId::Telegram,
            conversation_id: "telegram:1".into(),
            message_id: "telegram:1:9".into(),
            text: "Now in German".into(),
            alert: false,
            url: None,
        });
    harness.run();
    assert_eq!(harness.state().snapshot.pressed_button(), None);
    harness.get_by_label("Now in German");
    harness
        .get_by_role_and_label(egui::accesskit::Role::Button, "Close")
        .click();
    harness.run();
    assert!(harness.query_by_label("Now in German").is_none());
    // The bot takes the buttons away.
    harness
        .state_mut()
        .snapshot
        .apply(AdapterEvent::MessageKeyboard {
            protocol: ProtocolId::Telegram,
            conversation_id: "telegram:1".into(),
            message_id: "telegram:1:9".into(),
            keyboard: None,
        });
    harness.run();
    assert!(harness.query_by_label("German").is_none());
}

/// The reply keyboard of a bot shows over the compose field. A press sends
/// the label, the draft stays, and a keyboard for one use goes away.
#[test]
fn a_reply_keyboard_sends_the_label_of_its_button() {
    use thinwire_protocol::ButtonAction;
    let mut state = InboxUi::ready();
    state.snapshot.apply(AdapterEvent::ChatKeyboard {
        protocol: ProtocolId::Telegram,
        conversation_id: "telegram:1".into(),
        keyboard: Some(thinwire_protocol::ReplyKeyboard {
            message_id: "telegram:1:9".into(),
            keyboard: thinwire_protocol::MessageKeyboard {
                rows: vec![vec![
                    keyboard_button("Yes please", ButtonAction::SendText),
                    keyboard_button("Share phone", ButtonAction::Unsupported),
                ]],
            },
            one_time: true,
        }),
    });
    state
        .snapshot
        .set_draft(ProtocolId::Telegram, "telegram:1", None, "my draft".into());
    state.snapshot.take_commands();
    let mut harness = harness(state);
    harness.run();
    harness
        .get_by_role_and_label(egui::accesskit::Role::Button, "Yes please")
        .click();
    // The send in flight shows a spinner, which repaints each frame.
    harness.run_steps(2);
    let sent: Vec<String> = harness
        .state_mut()
        .snapshot
        .take_commands()
        .into_iter()
        .filter_map(|command| match command {
            thinwire_protocol::AdapterCommand::SendText { body, .. } => Some(body),
            _ => None,
        })
        .collect();
    assert_eq!(sent, ["Yes please"]);
    assert_eq!(harness.state().snapshot.pane.compose, "my draft");
    assert!(harness.query_by_label("Yes please").is_none(), "one use");
}

/// Cmd-K opens the chat switcher. The text finds a chat, Enter opens it,
/// and the switcher closes. Esc closes it with no change.
#[test]
fn the_switcher_finds_a_chat_and_enter_opens_it() {
    let mut harness = harness(InboxUi::ready());
    harness.run();
    assert_eq!(
        harness.state().snapshot.pane.conversation.as_deref(),
        Some("telegram:1")
    );
    harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::K);
    harness.run();
    assert!(super::switcher::is_open(&harness.ctx));
    harness.get_by_label("Open Bob, Telegram").hover();
    harness.key_press(egui::Key::Escape);
    harness.run();
    assert!(!super::switcher::is_open(&harness.ctx));

    harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::K);
    harness.run();
    harness
        .get_by_label(super::switcher::FIELD_NAME)
        .type_text("bo");
    harness.run();
    assert!(harness.query_by_label("Open Ada, Telegram").is_none());
    harness.key_press(egui::Key::Enter);
    // Bob has no page yet, so the thread shows a spinner and never settles.
    harness.run_steps(3);
    assert!(!super::switcher::is_open(&harness.ctx));
    assert_eq!(
        harness.state().snapshot.pane.conversation.as_deref(),
        Some("telegram:2")
    );
    assert_eq!(
        harness.state().sends,
        0,
        "Enter in the switcher sends nothing"
    );
}

/// The frame of the compose field and the text in it.
fn compose_rects(harness: &Harness<'static, InboxUi>) -> (egui::Rect, egui::Rect) {
    let frame = harness
        .ctx
        .read_response(egui::Id::unique("thread-compose").with("frame"))
        .expect("frame")
        .rect;
    let text = harness
        .get_by_role(egui::accesskit::Role::MultilineTextInput)
        .rect();
    (frame, text)
}

/// The frame of the compose field grows up from a fixed bottom edge, in no
/// frame of a typed line. A wheel moves only a text that has more rows than
/// the field shows, and never the frame.
#[test]
fn the_compose_field_does_not_wobble_while_typing_or_scrolling() {
    use egui::accesskit::Role;

    for scale in [1.0, 1.1, 1.25, 1.5, 1.7, 2.0] {
        let mut harness = Harness::builder()
            .with_size(egui::vec2(960.0, 720.0))
            .with_pixels_per_point(scale)
            .build_ui_state(draw, InboxUi::ready());
        theme::install(&harness.ctx);
        harness.run();
        harness
            .get_by_role_and_label(Role::MultilineTextInput, "Message")
            .click();
        harness.run();
        let bottom = compose_rects(&harness).0.bottom();
        let mut wheel_moved_text = false;
        for line in 0..7 {
            if line > 0 {
                harness.key_press_modifiers(egui::Modifiers::SHIFT, egui::Key::Enter);
                harness.step();
            }
            for word in ["the garden ", "has nine tall ", "lemon trees"] {
                harness
                    .get_by_role(Role::MultilineTextInput)
                    .type_text(word);
                for _ in 0..4 {
                    harness.step();
                    let frame = compose_rects(&harness).0;
                    assert!(
                        (frame.bottom() - bottom).abs() <= 1.0,
                        "scale {scale}, line {line}: the frame ends at {}, not {bottom}",
                        frame.bottom()
                    );
                }
            }
            harness.run();
            let (frame, text) = compose_rects(&harness);
            // The padding of the frame is more than 24 points.
            let fits = text.height() <= frame.height() - 24.0;
            harness.hover_at(frame.center());
            for up in [30.0, -30.0] {
                harness.event(egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: egui::vec2(0.0, up),
                    phase: egui::TouchPhase::Move,
                    modifiers: egui::Modifiers::NONE,
                    source: egui::MouseWheelSource::Unknown,
                });
                for _ in 0..12 {
                    harness.step();
                    let (frame_now, text_now) = compose_rects(&harness);
                    assert_eq!(frame_now, frame, "the frame does not scroll");
                    if fits {
                        assert_eq!(text_now, text, "scale {scale}, line {line}");
                    } else {
                        wheel_moved_text |= text_now != text;
                    }
                }
            }
        }
        let draft = &harness.state().snapshot.pane.compose;
        assert_eq!(draft.lines().count(), 7, "scale {scale}");
        assert!(wheel_moved_text, "scale {scale}: a long draft scrolls");
    }
}

/// A click on the padding around the text gives the field the focus.
#[test]
fn a_click_on_the_edge_of_the_compose_field_focuses_it() {
    let mut harness = harness(InboxUi::ready());
    harness.run();
    let frame = compose_rects(&harness).0;
    let edge = frame.left_center() + egui::vec2(4.0, 0.0);
    harness.hover_at(edge);
    harness.drag_at(edge);
    harness.drop_at(edge);
    harness.run();
    assert!(compose_has_focus(&harness));
}
