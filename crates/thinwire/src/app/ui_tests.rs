//! Source-text tests for the egui files. State tests live in `thinwire-core`.

#![allow(
    unused_imports,
    reason = "shared import list with the core state tests"
)]

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

#[cfg(feature = "whatsapp-web")]
use thinwire_protocol::WhatsAppPhoneVault;
use thinwire_protocol::{
    AdapterCommand, AdapterEvent, AdapterStatus, ChatMessage, Conversation, Delivery,
    DiscordAdapter, ProtocolCapabilities, ProtocolId, TelegramApiSource, TelegramAuthError,
    TelegramAuthPhase, TelegramAuthStep, TelegramCodeVia, TelegramSecretVault, catalog,
    parse_telegram_chat_id, telegram_api_available,
};

use thinwire_core::secrets::OsBackend;
use thinwire_core::secrets::{SecretKey, SecretStore};
use thinwire_core::state::test_support::*;
use thinwire_core::state::*;

#[test]
fn inbox_and_thread_scroll_and_show_load_states() {
    let ui = include_str!("ui.rs");
    let rail = &ui[ui.find("fn account_rail").expect("account rail")..];
    let rail = &rail[..rail.find("\nfn ").expect("next fn")];
    assert!(
        !rail.contains("inbox_scroll("),
        "the chat list is not under the account list"
    );
    let chats = &ui[ui.find("fn chat_column").expect("chat column")..];
    let chats = &chats[..chats.find("\nfn ").expect("next fn")];
    assert!(chats.contains("inbox_scroll("));
    let scroll = &ui[ui.find("fn inbox_scroll(").expect("inbox scroll")..];
    let scroll = &scroll[..scroll.find("\nfn inbox(").expect("inbox")];
    assert!(scroll.contains("ScrollArea::vertical()"));
    assert!(ui.contains(".stick_to_bottom(true)"));
    assert!(ui.contains("scroll_to_me"));
    assert!(ui.contains("LOADING_CHATS_STATUS"));
    assert!(ui.contains("inbox_placeholder"));
    assert!(ui.contains("Loading messages…"));
    assert!(ui.contains("No messages in this chat."));
    assert!(!ui.contains("No conversations yet."));
}

#[test]
fn compose_ui_uses_enter_multiline_and_disabled_send() {
    let ui = include_str!("ui.rs");
    let compose = &ui[ui.find("fn compose(").expect("compose")..];
    let compose = &compose[..compose.find("\nfn ").expect("next")];
    // The field shows the draft of the core, or the text with a completed
    // mention in the frame of the completion.
    assert!(
        compose.contains(
            "let compose_text = mention.text.as_deref().unwrap_or(&snapshot.pane.compose);"
        )
    );
    assert!(compose.contains("edited(ui, compose_text"));
    assert!(compose.contains("TextEdit::multiline(text)"));
    // The mention list takes Enter before the send, and only for the pane
    // with the focus.
    let mention = compose
        .find("super::mention::show(ui, snapshot, compose_id, anchor)")
        .expect("mention list");
    let send = compose
        .find("if enter && !other && !shift && compose_open {")
        .expect("send");
    assert!(mention < send, "the list reads Enter first");
    assert!(compose.contains("if compose_open && !hints.passive {"));
    assert!(compose.contains(".event_filter(mention.event_filter())"));
    // Plain Enter sends and is eaten, so the field does not also add a line.
    // Shift+Enter misses this branch. A closed topic or a removed Signal
    // device sets compose_open false, so Enter does not send and Send is off.
    assert!(
        compose.contains("if enter && !other && !shift && compose_open {"),
        "plain Enter sends only while compose is open"
    );
    assert!(compose.contains("Intent::SendDraft {"));
    assert!(compose.contains("consume_key(egui::Modifiers::NONE, egui::Key::Enter)"));
    assert!(compose.contains("let compose_open = !closed && !sending_off;"));
    assert!(compose.contains("snapshot.signal_device_removed()"));
    assert!(compose.contains("snapshot.signal_read_only_reason()"));
    assert!(compose.contains(".interactive(compose_open)"));
    assert!(compose.contains("add_enabled_ui(snapshot.can_send()"));
    assert!(ui.contains("request_focus(compose_id)"));
    assert!(ui.contains("\"Not sent.\""));
    assert!(ui.contains("\"Retry\""));
}

#[test]
fn login_copy_has_no_developer_words_and_one_cancel() {
    let auth = include_str!("auth.rs");
    let draw = &auth[auth.find("pub(crate) fn draw(").expect("draw")..];
    let draw = &draw[..draw.find("fn need_credentials(").expect("next")];
    for word in ["adapter", "UI thread", "TDLib", "tdlib-rs", "secret store"] {
        assert!(!draw.contains(word), "{word}");
    }
    let steps = &auth[auth.find("fn telegram_phone(").expect("phone")..];
    for word in [
        "adapter",
        "UI thread",
        "TDLib",
        "secret store",
        "Optional",
        "optional",
    ] {
        assert!(!steps.contains(word), "{word}");
    }
    assert!(!TELEGRAM_STUB_UNTIL_READY.contains("TDLib"));
    assert!(auth.contains("\"Two-step verification\""));
    assert!(auth.contains("\"Enter your Telegram password.\""));
    assert!(auth.contains("\"12345\"") && auth.contains("\"word or phrase\""));
    assert!(auth.contains("\"Change number\""));
    assert!(auth.contains("\"Send a new code\""));
    let code = &auth[auth.find("fn telegram_code(").expect("code")..];
    let code = &code[..code.find("\nfn ").expect("next")];
    assert!(
        !code.contains("password(true)"),
        "the code field shows digits"
    );
    let ui = include_str!("ui.rs");
    let strip = &ui[ui.find("fn status_strip(").expect("strip")..];
    let strip = &strip[..strip.find("\nfn ").expect("next")];
    assert!(!strip.contains("\"Cancel\""));
}

#[test]
fn thread_draws_bubbles_by_side_with_times_and_day_breaks() {
    let ui = include_str!("ui.rs");
    let bubble = &ui[ui.find("fn bubble(").expect("bubble")..];
    let bubble = &bubble[..bubble.find("\nfn ").expect("next")];
    assert!(bubble.contains("palette.out"));
    assert!(bubble.contains("day_pill(ui, day)"));
    assert!(bubble.contains("egui::Align::Max"));
    assert!(bubble.contains("egui::Align::Min"));
    assert!(bubble.contains("layout.day_break"));
    assert!(bubble.contains("layout.show_sender"));
    assert!(bubble.contains("bubble_meta("));
    assert!(bubble.contains(".selectable(true)"));
    assert!(bubble.contains(".wrap()"));
    assert!(
        !bubble.contains("Color32::from_rgb"),
        "colors come from the theme"
    );
    assert!(ui.contains("thread_rows(snapshot.selected_messages(), is_group"));
    assert!(ui.contains("list_time(row.last_at, &now)"));
    // Times come from the view's clock only (#120), never the system clock.
    assert!(!ui.contains("ZonedDateTime::now") && !ui.contains("TimeZone::system"));
}

#[test]
fn keychain_notice_shows_only_when_secrets_stay_in_memory() {
    use super::ui::{KEYCHAIN_UNAVAILABLE_NOTICE, keychain_notice};
    assert_eq!(
        keychain_notice(SecretStore::memory().persistence()),
        Some(KEYCHAIN_UNAVAILABLE_NOTICE)
    );
    let attaching = SecretStore::detached_for_test();
    assert_eq!(
        keychain_notice(attaching.persistence()),
        None,
        "no notice while loading"
    );
    attaching.complete_ready_attach_for_test(&[]);
    attaching.set_backend_for_test(OsBackend::SecretService);
    assert_eq!(
        keychain_notice(attaching.persistence()),
        None,
        "Secret Service keeps it"
    );
    attaching.set_backend_for_test(OsBackend::Native);
    assert_eq!(keychain_notice(attaching.persistence()), None);
    attaching.set_backend_for_test(OsBackend::KernelKeyring);
    assert_eq!(
        keychain_notice(attaching.persistence()),
        Some(super::ui::KEYCHAIN_UNTIL_RESTART_NOTICE),
        "keyutils is lost at restart"
    );
    let ui = include_str!("ui.rs");
    let strip = &ui[ui.find("fn status_strip(").expect("strip")..];
    let strip = &strip[..strip.find("\nfn ").expect("next")];
    assert!(strip.contains("keychain_notice(snapshot.persistence())"));
    assert_eq!(
        ui.matches("keychain_notice(snapshot.persistence())")
            .count(),
        1,
        "one notice only"
    );
}

#[test]
fn keys_are_read_once_in_the_center_panel() {
    let auth = include_str!("auth.rs");
    assert!(
        !auth.contains("key_pressed"),
        "auth.rs does not read keys again"
    );
    let ui = include_str!("ui.rs");
    let center = &ui[ui.find("fn center_panel(").expect("center")..];
    let center = &center[..center.find("\nfn ").expect("next")];
    assert!(center.contains("Intent::Key(AuthKey::Enter)"));
    assert!(center.contains("Intent::Key(AuthKey::Escape)"));
    let inbox = &ui[ui.find("fn inbox_keys(").expect("inbox keys")..];
    let inbox = &inbox[..inbox.find("\nfn ").expect("next")];
    assert!(inbox.contains("m.focused()).is_none()"));
    assert!(inbox.contains("inbox_list_id"));
    assert!(inbox.contains("CenterView::Thread"));
    assert!(inbox.contains("Intent::MoveInbox"));
    assert!(inbox.contains("visible_focused_row()"));
    assert!(inbox.contains("Intent::SelectConversation"));
    assert!(!inbox.contains("selected_conversation.clone()"));
}

#[test]
fn phone_step_shows_only_after_the_adapter_asks_for_it() {
    let store = SecretStore::memory();
    seed_override(&store);
    let mut snapshot = Snapshot::new();
    snapshot.open_telegram(&store);
    assert_eq!(snapshot.auth, AuthScreen::TelegramConnecting);
    assert_eq!(
        auth_steps(&mut snapshot),
        vec![TelegramAuthStep::ApiCredentials]
    );
    snapshot.telegram_phone = "+15551234567".into();
    snapshot.center_key(AuthKey::Enter, &store);
    assert!(
        auth_steps(&mut snapshot).is_empty(),
        "no phone before NeedPhone"
    );

    snapshot.apply(AdapterEvent::TelegramAuth {
        phase: TelegramAuthPhase::Failed,
    });
    assert_eq!(snapshot.auth, AuthScreen::TelegramConnecting);
    assert!(snapshot.can_submit_auth(), "Try again is enabled");
    snapshot.center_key(AuthKey::Enter, &store);
    snapshot.center_key(AuthKey::Enter, &store);
    let commands = snapshot.take_commands();
    assert!(
        matches!(
            commands.as_slice(),
            [
                AdapterCommand::Disconnect {
                    protocol: ProtocolId::Telegram
                },
                AdapterCommand::TelegramAuth {
                    step: TelegramAuthStep::ApiCredentials,
                    epoch: 0
                }
            ]
        ),
        "Try again restarts the client once (qa R59): {commands:?}"
    );
    snapshot.apply(AdapterEvent::TelegramAuth {
        phase: TelegramAuthPhase::NeedPhone,
    });
    assert_eq!(snapshot.auth, AuthScreen::TelegramPhone);
    let auth = include_str!("auth.rs");
    assert!(auth.contains("\"Try again\""));
}

#[test]
fn resuming_screen_shows_the_keychain_wait_text() {
    let ui = include_str!("ui.rs");
    let resuming = &ui[ui.find("fn resuming(").expect("resuming")..];
    let resuming = &resuming[..resuming.find("\nfn ").expect("next")];
    assert!(
        resuming.contains("keychain_wait_text("),
        "no bare spinner (qa R1)"
    );
}

#[test]
fn word_and_phrase_codes_keep_their_letters() {
    use super::auth::code_is_digits;
    assert!(code_is_digits(None));
    assert!(code_is_digits(Some(TelegramCodeVia::Sms)));
    assert!(code_is_digits(Some(TelegramCodeVia::TelegramApp)));
    assert!(!code_is_digits(Some(TelegramCodeVia::SmsWord)));
    let auth = include_str!("auth.rs");
    let code = &auth[auth.find("fn telegram_code(").expect("code")..];
    let code = &code[..code.find("\nfn ").expect("next")];
    let guard = code.find("if digits_only").expect("guard");
    let filter = code.find("retain(|c| c.is_ascii_digit())").expect("filter");
    assert!(guard < filter, "the digit filter runs only for digit codes");
}

#[test]
fn a_live_session_hides_add_account_and_cancel_keeps_it() {
    let store = SecretStore::memory();
    let mut snapshot = ready_with_chats(&store);
    store.set_secret(SecretKey::Session, "live-session");
    assert!(snapshot.telegram_ready());
    assert!(
        !snapshot.can_add_account(),
        "no new login of the linked account (ux F8)"
    );
    snapshot.open_add_account(&store);
    assert_eq!(snapshot.auth, AuthScreen::Idle);
    assert!(snapshot.take_commands().is_empty());

    snapshot.open_api_override(&store);
    assert_eq!(
        snapshot.auth,
        AuthScreen::Idle,
        "no Advanced while signed in"
    );
    // A form can still be over a live session (for example one opened just
    // before Ready). Cancel then closes the form only.
    snapshot.auth = AuthScreen::TelegramApi;
    snapshot.center_key(AuthKey::Escape, &store);
    assert_eq!(snapshot.auth, AuthScreen::Idle);
    assert!(snapshot.telegram_ready(), "Cancel does not sign out");
    assert!(
        !snapshot
            .take_commands()
            .iter()
            .any(|command| matches!(command, AdapterCommand::Disconnect { .. })),
        "no Disconnect on a live session, so the worker never logs out"
    );
    assert_eq!(
        store.get(SecretKey::Session).expect("read").as_deref(),
        Some("live-session"),
        "the session marker stays"
    );
    assert_eq!(
        snapshot.visible_conversations().len(),
        2,
        "the chat list stays"
    );
    assert_eq!(snapshot.center_view(), CenterView::Thread);

    let ui = include_str!("ui.rs");
    let footer = &ui[ui.find("fn rail_footer(").expect("sidebar foot")..];
    let footer = &footer[..footer.find("\nfn ").expect("next")];
    // ADR 0014: Add account stays, and opens the menu of every service. A
    // linked Telegram account adds a second one, not a new login of the
    // first.
    let button = footer.find("\"Add account\"").expect("button");
    let menu = footer.find("add_account_menu").expect("menu");
    assert!(button < menu, "Add account opens the service menu");
    let menu = &ui[ui.find("fn settings_menu(").expect("settings menu")..];
    let menu = &menu[..menu.find("\nfn ").expect("next")];
    let advanced = menu.find("\"Advanced\"").expect("advanced");
    assert!(
        menu[..advanced].contains("can_add_account()"),
        "Advanced has its own guard"
    );
}

#[test]
fn slack_sign_in_is_compiled_only_with_the_feature() {
    let ui = include_str!("ui.rs");
    let on = ui
        .find("#[cfg(feature = \"slack-oauth\")]\nfn add_slack_workspace")
        .expect("feature-on helper");
    let off = ui
        .find("#[cfg(not(feature = \"slack-oauth\"))]\nfn add_slack_workspace")
        .expect("feature-off helper");
    let on_body = &ui[on..off];
    assert!(on_body.contains("Add Slack workspace"));
    assert!(on_body.contains("Persistence::Loading"));
    assert!(on_body.contains("SlackIntent::Connect"));
    assert!(on_body.contains("SlackIntent::Cancel"));
    let off_body = &ui[off..];
    let off_body = &off_body[..off_body.find("\nfn ").expect("next")];
    assert!(
        !off_body.contains("Add Slack workspace"),
        "the default build helper draws no Slack control"
    );
    let first = &ui[ui.find("fn first_run(").expect("first")..];
    let first = &first[..first.find("\nfn ").expect("next")];
    assert!(first.contains("add_slack_workspace("));
    assert!(!first.contains("Add Slack workspace"));
    let footer = &ui[ui.find("fn rail_footer(").expect("sidebar foot")..];
    let footer = &footer[..footer.find("\nfn ").expect("next")];
    assert!(footer.contains("add_slack_workspace("));
}

#[test]
fn auth_ui_is_telegram_only_this_beat() {
    let src = include_str!("auth.rs");
    assert!(src.contains("TELEGRAM_API_ID"));
    assert!(src.contains("credentials missing") || src.contains("Credentials missing"));
    assert!(src.contains("my.telegram.org"));
    assert!(src.contains("Cancel"));
    assert!(src.contains("Send code"));
    assert!(!src.contains("Continue (stub)"));
    assert!(!src.contains("Send code (stub)"));
    assert!(!src.contains("Finish (stub)"));
    assert!(!src.contains("WhatsApp"));
    assert!(!src.contains("Discord"));
    assert!(!src.contains("Slack"));
    assert!(!src.contains("UserAccount"));
    assert!(!src.contains("user_token"));
    let ui = include_str!("ui.rs");
    assert!(ui.contains("not ready"));
    assert!(ui.contains("Start with Telegram"));
    assert!(!ui.contains("not login peers"));
    assert!(!ui.contains("Experimental chips stay visible"));
    assert!(!ui.contains("tokio worker"));
    assert!(!ui.contains("Supported goals:"));
    assert!(!ui.contains("Telegram is live"));
    assert!(!ui.contains("caps.detail"));
    assert!(!ui.contains("account.caps.short_label"));
    assert!(!ui.contains("\"Experimental\""));
    assert!(!ui.contains("my.telegram.org"));
    assert!(TDLIB_UNAVAILABLE_BANNER.contains("telegram-tdlib"));
    assert!(src.contains("stub_banner("));
    assert!(ui.contains("stub_banner"));
}

/// #248: the Signal screens are behind `signal-local`, the notice shows
/// the Signal risk line of the README, and the app names no AGPL crate.
#[test]
fn signal_ui_is_feature_gated_and_uses_the_helper() {
    let app = include_str!("mod.rs");
    assert!(app.contains("#[cfg(feature = \"signal-local\")]\nmod signal_gate;"));
    let ui = include_str!("ui.rs");
    assert!(ui.contains("signal_linking_available"));
    assert!(ui.contains("signal_gate::link_offer"));
    assert!(!ui.contains("Review Signal notice"));
    let gate = include_str!("signal_gate.rs");
    // ADR 0013 decision 9: the gate shows the same text as the README.
    // The copy lives next to SIGNAL_NOTICE_VERSION so a text change shows
    // the notice again.
    assert!(gate.contains("SIGNAL_NOTICE_RISK"));
    assert!(gate.contains("colored_label"));
    assert!(gate.contains("SIGNAL_NOTICE_HELPER"));
    assert!(gate.contains("SIGNAL_NOTICE_NO_URL"));
    assert!(
        !gate.contains("full-screen notice with this text"),
        "the gate omits the README sentence about the screen"
    );
    assert!(!gate.contains("Review Signal notice"));
    let notice = include_str!("../../../thinwire-core/src/signal_notice.rs");
    assert!(notice.contains("SIGNAL_NOTICE_VERSION"));
    assert!(notice.contains("SIGNAL_NOTICE_HELPER"));
    assert!(notice.contains("Signal: no supported third-party API, expect breakage."));
    assert!(notice.contains(
        "The app shows a full-screen notice with this text before any provisioning QR code."
    ));
    assert!(notice.contains("No provisioning URL is shown on this screen."));
    let readme = include_str!("../../../../README.md");
    assert!(readme.contains("Signal: no supported third-party API, expect breakage."));
    // The harness tests draw the labels and the read-only line.
    // These checks keep the same names on the draw path.
    assert!(ui.contains("SIGNAL_PREVIOUS_ACCOUNT"));
    assert!(ui.contains("signal_retained_chip_label"));
    assert!(ui.contains("Signal: no supported third-party API, expect breakage."));
    assert!(ui.contains("signal_read_only_reason()"));
    // Retained rows stay in the switcher. No line says they return after a link.
    assert!(!ui.contains("signal_history_kept_line"));
    assert!(
        !include_str!("../../../thinwire-protocol/src/signal.rs")
            .contains("It shows again after you link.")
    );
    assert!(!gate.contains("local build"), "Signal is in release builds");
    // With no helper program the entry stays, disabled, with the reason.
    assert!(gate.contains("helper_missing(ProtocolId::Signal)"));
    assert!(gate.contains("Needs the Signal helper. Reinstall thinwire."));
    // The app names no AGPL Signal crate: the adapter is the MIT one.
    assert!(app.contains("thinwire_protocol::signal_helper_adapter("));
    assert!(!app.contains("thinwire_signal::"));
    // A comment can name a helper program. No other line names an AGPL crate.
    let manifest = include_str!("../../Cargo.toml");
    let names = |agpl: &str| {
        manifest
            .lines()
            .filter(|line| !line.trim_start().starts_with('#'))
            .any(|line| line.contains(agpl))
    };
    assert!(!names("thinwire-signal"), "no AGPL dependency");
    assert!(!names("thinwire-whatsapp"), "no AGPL dependency");
}

/// A copy or a cut in a text field must reach the OS clipboard. eframe
/// does that only with its `clipboard` feature, and the workspace turns the
/// default features of eframe off.
#[test]
fn eframe_writes_to_the_os_clipboard() {
    let manifest = include_str!("../../../../Cargo.toml");
    let start = manifest.find("\neframe = {").expect("eframe dependency");
    let entry = &manifest[start..];
    let entry = &entry[..entry.find("] }").expect("end of the eframe entry")];
    assert!(
        entry.contains("\"clipboard\""),
        "eframe needs the `clipboard` feature"
    );
}

#[test]
fn whatsapp_spike_ui_is_feature_gated() {
    let app = include_str!("mod.rs");
    assert!(app.contains("#[cfg(feature = \"whatsapp-web\")]\nmod whatsapp_gate;"));
    let ui = include_str!("ui.rs");
    assert!(ui.contains("not ready"));
    assert!(ui.contains("whatsapp_pairing_available"));
    assert!(ui.contains("whatsapp_gate::link_offer"));
    assert!(ui.contains("\"Unofficial\""));
    assert!(ui.contains("notice_label("));
    assert!(!ui.contains("Review WhatsApp ban risk"));
    let gate = include_str!("whatsapp_gate.rs");
    assert!(gate.contains("CRITIC_RISK_BULLETS"));
    assert!(gate.contains("WhatsApp: unofficial, ban risk"));
    assert!(gate.contains(
        "Unofficial linked-device pairing can get a personal account banned. This is not a supported messenger."
    ));
    assert!(gate.contains("colored_label"));
    assert!(!gate.contains("Review WhatsApp ban risk"));
    assert!(gate.contains("No QR code and no pair code are shown on this screen."));
    assert!(
        !gate
            .split(|ch: char| !ch.is_ascii_alphabetic())
            .any(|word| word.eq_ignore_ascii_case("reliable"))
    );
    // ADR 0013: a release turns the feature on, and the helper carries the
    // client. The default test script stays feature-off.
    let os_zips = include_str!("../../../../.github/workflows/os-zips.yml");
    assert!(os_zips.contains("whatsapp-web"));
    let test_sh = include_str!("../../../../scripts/test.sh");
    assert!(!test_sh.contains("whatsapp-web"));
    // With no helper program the entry stays, disabled, with the reason.
    assert!(gate.contains("helper_missing(ProtocolId::WhatsApp)"));
    assert!(gate.contains("Needs the WhatsApp helper. Reinstall thinwire."));
    // The app names no AGPL WhatsApp crate: the adapter is the MIT one.
    assert!(app.contains("thinwire_protocol::whatsapp_helper_adapter("));
    assert!(!app.contains("thinwire_whatsapp::"));
}

/// Try again on a failed keychain read goes through the core, and the core
/// reads the keychain again off the UI thread.
#[test]
fn keychain_try_again_reaches_the_core_attach() {
    let ui = include_str!("ui.rs");
    let screen = &ui[ui.find("fn keychain_failed(").expect("screen")..];
    let screen = &screen[..screen.find("\nfn ").expect("next")];
    assert!(screen.contains("KEYCHAIN_READ_FAILED"));
    assert!(screen.contains("out.push(Intent::RetryKeychain)"));
    let core = include_str!("../../../thinwire-core/src/core.rs");
    assert!(core.contains("Intent::RetryKeychain => self.state.retry_keychain()"));
    let retry = &core[core.find("take_keychain_retry()").expect("retry")..];
    let retry = &retry[..retry.find('}').expect("end")];
    assert!(retry.contains("spawn_os_retry("));
}

/// qa L1: a hint the frame did not draw stays in the core for a later frame.
#[test]
fn hints_count_as_used_only_where_their_widget_draws() {
    let store = SecretStore::memory();
    let mut snapshot = ready_with_chats(&store);
    snapshot.select_conversation(telegram_chat(1, "Alice", 1).id);
    assert!(snapshot.wants_focus_compose());
    assert!(
        snapshot.wants_focus_compose(),
        "reading the hint does not clear it"
    );

    let src = include_str!("mod.rs");
    let ui_fn = &src[src.find("fn ui(").expect("ui")..];
    let ui_fn = &ui_fn[..ui_fn.find("\n    fn ").expect("next fn")];
    let draw = ui_fn.find("ui::draw(").expect("draw");
    let settle = ui_fn.find("hints.settle(&mut self.core)").expect("settle");
    assert!(draw < settle, "the core hint clears after the draw");

    let ui = include_str!("ui.rs");
    let settle = &ui[ui.find("fn settle(").expect("settle")..];
    let settle = &settle[..settle.find("\n    }\n").expect("end")];
    for (used, take) in [
        ("self.used_focus_compose", "core.take_focus_compose()"),
        (
            "self.used_scroll_to_selected",
            "core.take_scroll_to_selected()",
        ),
        (
            "self.used_scroll_to_focused",
            "core.take_scroll_to_focused()",
        ),
        (
            "self.used_scroll_to_message",
            "core.take_scroll_to_message()",
        ),
    ] {
        let at = settle.find(used).expect(used);
        assert!(settle[at..].contains(take), "{take} only when it was used");
    }
    assert_eq!(ui.matches("hints.take_focus_compose()").count(), 1);
    let compose = &ui[ui.find("fn compose(").expect("compose")..];
    assert!(compose.contains("hints.take_focus_compose()"));
    assert_eq!(ui.matches("hints.take_scroll_to_selected()").count(), 1);
    let inbox = &ui[ui.find("fn inbox(").expect("inbox")..];
    let inbox = &inbox[..inbox.find("\nfn ").expect("next")];
    let rows_only = inbox.find("InboxState::Rows").expect("rows");
    assert!(inbox.find("hints.take_scroll_to_selected()").expect("take") > rows_only);
}

#[test]
fn a_ready_loading_line_stays_busy_until_the_history_loads() {
    use super::ui::{busy_line, status_strip_visible};
    let store = SecretStore::memory();
    let mut snapshot = ready_with_chats(&store);
    snapshot.apply(AdapterEvent::ChatListLoaded {
        protocol: ProtocolId::Telegram,
    });
    snapshot.apply(AdapterEvent::HistoryLoaded {
        protocol: ProtocolId::Telegram,
        conversation_id: "telegram:1".into(),
        store_cursor: None,
    });
    assert!(!snapshot.is_loading());
    // Open a chat: its history starts to load.
    snapshot.select_conversation("telegram:2".into());
    let status = |status, detail: &str| AdapterEvent::Status {
        protocol: ProtocolId::Telegram,
        status,
        detail: detail.into(),
    };
    snapshot.apply(status(AdapterStatus::Ready, "Loading recent messages."));
    assert!(snapshot.is_loading());
    assert!(!snapshot.status_is_idle(), "busy while the history loads");
    assert_eq!(
        busy_line(&snapshot).as_deref(),
        Some(LOADING_MESSAGES_STATUS),
        "the loading line shows beside the menu"
    );
    assert!(
        !status_strip_visible(&snapshot, None),
        "a load does not push the window down"
    );

    snapshot.apply(AdapterEvent::HistoryLoaded {
        protocol: ProtocolId::Telegram,
        conversation_id: "telegram:2".into(),
        store_cursor: None,
    });
    assert!(!snapshot.is_loading());
    assert!(snapshot.status_is_idle());
    assert!(!status_strip_visible(&snapshot, None));
    assert_eq!(
        busy_line(&snapshot),
        None,
        "the spinner goes when the load ends"
    );

    snapshot.apply(status(AdapterStatus::Ready, "Message sent."));
    assert!(snapshot.status_is_idle(), "a finished send is idle");
}

#[test]
fn notifications_reach_the_os_thread_and_the_title_counts_unread() {
    use super::window_title;
    assert_eq!(window_title(0), "thinwire");
    assert_eq!(window_title(3), "thinwire (3)");

    let app = include_str!("mod.rs");
    let pass = &app[app.find("fn ui(&mut self").expect("ui")..];
    let pass = &pass[..pass.find("\n    }\n").expect("end")];
    let intents = pass
        .find("self.notification_intents(")
        .expect("focus and clicks");
    let dispatch = pass.find("self.core.dispatch(intent)").expect("dispatch");
    let send = pass
        .find("self.notifier.send(self.core.take_notify())")
        .expect("to the OS thread");
    assert!(
        intents < dispatch && dispatch < send,
        "intents, then dispatch, then show"
    );
    assert!(pass.contains("self.update_title("));
    assert!(app.contains("Intent::WindowFocus(focused)"));
    assert!(
        app.contains("ViewportCommand::Focus"),
        "a click raises the window"
    );

    let ui = include_str!("ui.rs");
    let control = &ui[ui.find("fn notification_control(").expect("switches")..];
    let control = &control[..control.find("\nfn ").expect("next")];
    assert!(control.contains("Intent::SetNotifications("));
    assert!(control.contains("Intent::SetNotificationPreview("));
    assert!(
        control.contains("theme::checkbox(ui, on, &mut hide"),
        "the preview switch needs notifications on"
    );
}

#[test]
fn focus_is_known_before_live_messages_and_unknown_counts_as_unfocused() {
    use super::resolve_focus;
    // qa L4: the platform value wins, then this frame's focus event, then
    // the last known value; unknown at start is unfocused.
    assert!(resolve_focus(Some(true), Some(false), Some(false)));
    assert!(!resolve_focus(None, Some(false), Some(true)));
    assert!(resolve_focus(None, None, Some(true)));
    assert!(!resolve_focus(None, None, None));

    // #87 review: the focus reaches the core before `pump()` applies live
    // messages of the same frame.
    let app = include_str!("mod.rs");
    let logic = &app[app.find("fn logic(").expect("logic")..];
    let logic = &logic[..logic.find("\n    }\n").expect("end")];
    let focus = logic.find("self.update_focus(ctx)").expect("focus first");
    let pump = logic.find("self.core.pump()").expect("pump");
    assert!(focus < pump);

    // A click asks for attention too: on Wayland, `Focus` does nothing.
    assert!(app.contains("ViewportCommand::RequestUserAttention("));
    // Exit: the last dismisses reach the OS thread, with a short wait.
    let exit = &app[app.find("fn finish_exit(").expect("exit")..];
    let exit = &exit[..exit.find("\n    }\n").expect("end")];
    assert!(exit.contains("self.notifier.send(self.core.take_notify())"));
    assert!(exit.contains("self.notifier.flush(NOTIFY_FLUSH_LIMIT)"));
}

/// #513: the count goes to the Dock or the launcher after the close of
/// this frame, so a close removes the badge at once. The exit clears it
/// again, with a short wait.
#[test]
fn the_unread_badge_follows_the_count_and_goes_at_a_close() {
    let app = include_str!("mod.rs");
    let logic = &app[app.find("fn logic(").expect("logic")..];
    let logic = &logic[..logic.find("\n    }\n").expect("end")];
    let pump = logic.find("self.core.pump()").expect("pump");
    let close = logic.find("self.handle_close(").expect("close");
    let badge = logic.find("self.update_badge()").expect("badge");
    assert!(pump < close && close < badge);
    let update = &app[app.find("fn update_badge(").expect("update")..];
    let update = &update[..update.find("\n    }\n").expect("end")];
    assert!(update.contains("self.close_gate == CloseGate::Open"));
    assert!(update.contains("badge_count()"));
    let exit = &app[app.find("fn finish_exit(").expect("exit")..];
    let exit = &exit[..exit.find("\n    }\n").expect("end")];
    assert!(exit.contains("self.badge.clear(BADGE_FLUSH_LIMIT)"));

    // The Settings switch shows only where the OS has a badge.
    let ui = include_str!("ui.rs");
    let control = &ui[ui.find("fn notification_control(").expect("switches")..];
    let control = &control[..control.find("\nfn ").expect("next")];
    assert!(control.contains("BadgeCount::SUPPORTED"));
    assert!(control.contains("Intent::SetUnreadBadge("));
}

/// A signed-in snapshot with no load running.
fn settled(store: &SecretStore) -> Snapshot {
    let mut snapshot = ready_with_chats(store);
    snapshot.apply(AdapterEvent::ChatListLoaded {
        protocol: ProtocolId::Telegram,
    });
    snapshot.apply(AdapterEvent::HistoryLoaded {
        protocol: ProtocolId::Telegram,
        conversation_id: "telegram:1".into(),
        store_cursor: None,
    });
    assert!(!snapshot.is_loading());
    snapshot
}

/// A send or a load shows beside the menu and takes no row, so the window
/// does not move down and up for it. Failures and errors stay on the strip.
#[test]
fn busy_lines_leave_the_strip_and_failures_stay_on_it() {
    use super::ui::{busy_line, status_strip_visible};
    let store = SecretStore::memory();
    let mut snapshot = settled(&store);
    snapshot.pane.compose = "hello".into();
    snapshot.send_compose();
    assert_eq!(busy_line(&snapshot).as_deref(), Some(SENDING_STATUS));
    assert!(
        !status_strip_visible(&snapshot, None),
        "a send does not push the window down"
    );

    let mut refresh = settled(&store);
    refresh.status_text = "Refreshing…".into();
    assert_eq!(busy_line(&refresh).as_deref(), Some("Refreshing…"));
    assert!(!status_strip_visible(&refresh, None));

    let mut failed = settled(&store);
    failed.status_text = "Could not load Telegram chats (TDLib 500).".into();
    assert_eq!(busy_line(&failed), None, "a failure is not busy");
    assert!(status_strip_visible(&failed, None));

    let mut error = settled(&store);
    error.error = Some(UserError {
        happened: "Chat not loaded.".into(),
        why: "Why.".into(),
        next: "Next.".into(),
    });
    assert!(
        status_strip_visible(&error, None),
        "an error keeps the strip"
    );
    assert_eq!(busy_line(&error), None);
}
