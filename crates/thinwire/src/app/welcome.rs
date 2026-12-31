//! The list of services: one row for each service of this build, with what
//! the user needs for it. It is the welcome screen, and Add account opens it
//! over the inbox.
//!
//! A click starts the login, with the full-screen warnings of WhatsApp and
//! Signal. Slack opens its install in the browser.
//! Discord has no login screen yet, so its row shows what to do.

use eframe::egui::{self, RichText};
use thinwire_core::secrets::Persistence;
use thinwire_core::state::{AccountRow, discord_token_steps, tdlib_compiled};
use thinwire_core::{Intent, SlackIntent, View};
use thinwire_protocol::{AdapterStatus, ProtocolId, ProtocolKind};

use super::theme::{self, radius, size, space};
use super::{icons, ui};

/// The side of the arrow at the end of a row.
const ARROW: f32 = 16.0;

/// The services that this build offers, in the order of the list.
pub(super) fn offered(snapshot: &View<'_>) -> Vec<ProtocolKind> {
    ProtocolKind::ALL
        .into_iter()
        .filter(|kind| snapshot.account_surface_visible(ProtocolId::primary(*kind)))
        .collect()
}

/// What the user needs for a login, and the risk of an unofficial client.
const fn needs(kind: ProtocolKind) -> &'static str {
    match kind {
        ProtocolKind::Telegram => "Phone number and login code",
        ProtocolKind::WhatsApp => "QR code · Unofficial, ban risk",
        ProtocolKind::Signal => "QR code · Unofficial, expect breakage",
        ProtocolKind::Slack => "Browser sign-in · Workspace app",
        ProtocolKind::Discord => "Bot token · Servers, no personal chats",
    }
}

/// What a click on a row does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    Add,
    ConnectSlack,
    CancelSlack,
    /// Show or hide the steps for the bot token.
    DiscordSteps,
    /// The row takes no click.
    Off,
}

/// The line under the name, and what a click does now.
fn state_of(
    kind: ProtocolKind,
    account: Option<&AccountRow>,
    snapshot: &View<'_>,
) -> (String, Action) {
    if let Some(row) = account.filter(|row| row.helper_missing()) {
        return (row.helper_missing_text(), Action::Off);
    }
    let status = account.map(|row| row.status);
    let failed = matches!(status, Some(AdapterStatus::Error | AdapterStatus::Refused));
    match kind {
        ProtocolKind::Telegram if !snapshot.has_api_credentials() => (
            "This build has no Telegram credentials. Set them in Settings > Advanced.".into(),
            Action::Add,
        ),
        ProtocolKind::Slack if status == Some(AdapterStatus::Connecting) => (
            "Approve the install in your browser. Click here to cancel.".into(),
            Action::CancelSlack,
        ),
        ProtocolKind::Slack if snapshot.persistence() == Persistence::Loading => {
            (needs(kind).into(), Action::Off)
        }
        ProtocolKind::Slack if failed => (
            "Slack did not connect. Click to try again.".into(),
            Action::ConnectSlack,
        ),
        ProtocolKind::Slack => (needs(kind).into(), Action::ConnectSlack),
        ProtocolKind::Discord if status == Some(AdapterStatus::Connecting) => {
            ("Connecting…".into(), Action::Off)
        }
        ProtocolKind::Discord if failed => (
            "Discord did not connect. Check the bot token.".into(),
            Action::DiscordSteps,
        ),
        ProtocolKind::Discord => (needs(kind).into(), Action::DiscordSteps),
        _ => (needs(kind).into(), Action::Add),
    }
}

/// The title and the row of each service.
pub(super) fn services(
    ui: &mut egui::Ui,
    snapshot: &View<'_>,
    kinds: &[ProtocolKind],
    out: &mut Vec<Intent>,
) {
    let palette = theme::palette(ui);
    let (title, lead) = if snapshot.adding_account() {
        (
            "Add an account",
            "Choose a service. You can have more than one account of each.",
        )
    } else {
        (
            "Welcome to thinwire",
            "Add an account to start. You can add more later.",
        )
    };
    ui.label(
        RichText::new(title)
            .text_style(theme::display())
            .color(palette.text),
    );
    ui.add_space(space::XS);
    ui.label(
        RichText::new(lead)
            .text_style(theme::secondary())
            .color(palette.text2),
    );
    // "Telegram is not signed in yet." says nothing new in this list. The
    // reason of a build with no Telegram client does.
    if !tdlib_compiled()
        && !snapshot.adding_account()
        && let Some(banner) = super::auth::stub_banner(snapshot)
    {
        ui.add_space(space::M);
        ui::note_box(ui, palette.warn, banner);
    }
    ui.add_space(space::L);
    ui.spacing_mut().item_spacing.y = space::XS;
    let steps_id = egui::Id::unique("welcome-discord-steps");
    for kind in kinds {
        // The account that a click links. The state of an account that the
        // user has already is not the state of this one.
        let first = ProtocolId::primary(*kind);
        let id = snapshot.account_to_add(*kind).unwrap_or(first);
        let row_of = |id: ProtocolId| {
            snapshot
                .accounts
                .iter()
                .find(|row| row.caps.id == id && row.signal_retained.is_none())
        };
        let account = row_of(first)
            .filter(|row| row.helper_missing())
            .or_else(|| row_of(id));
        let (line, action) = state_of(*kind, account, snapshot);
        let clicked = service_row(ui, *kind, &line, action);
        let mut steps = ui.data(|data| data.get_temp(steps_id).unwrap_or(false));
        if clicked {
            match action {
                Action::Add => out.push(Intent::AddAccount(*kind)),
                Action::ConnectSlack if id == first => {
                    out.push(Intent::Slack(SlackIntent::Connect));
                }
                Action::ConnectSlack => out.push(Intent::AddAccount(*kind)),
                Action::CancelSlack => out.push(Intent::Slack(SlackIntent::Cancel)),
                Action::DiscordSteps => {
                    steps = !steps;
                    ui.data_mut(|data| data.insert_temp(steps_id, steps));
                    // The next start reads the token of a second bot only
                    // when the settings name its account.
                    if steps && id != first {
                        out.push(Intent::AddAccount(*kind));
                    }
                }
                Action::Off => {}
            }
        }
        if *kind == ProtocolKind::Discord && steps {
            ui::note_box(ui, palette.accent, &discord_token_steps(id));
        }
    }
}

/// One service: its tile, its name, one line, and an arrow. The whole row
/// is one button. `true` on a click.
fn service_row(ui: &mut egui::Ui, kind: ProtocolKind, line: &str, action: Action) -> bool {
    let palette = theme::palette(ui);
    let enabled = action != Action::Off;
    let width = ui.available_width();
    let text_width =
        (width - theme::ROW_INSET.x * 2.0 - theme::TILE_SIDE - space::M * 2.0 - ARROW).max(48.0);
    let name = ui.painter().layout_no_wrap(
        kind.display_name().to_owned(),
        theme::row_title().resolve(ui.style()),
        if enabled { palette.text } else { palette.text3 },
    );
    let caption = ui.painter().layout(
        line.to_owned(),
        egui::FontId::new(size::SECONDARY, egui::FontFamily::Proportional),
        palette.text2,
        text_width,
    );
    let text_height = name.size().y + 2.0 + caption.size().y;
    let height = text_height.max(theme::TILE_SIDE) + theme::ROW_INSET.y * 2.0;
    let sense = if enabled {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let (rect, mut response) = ui.allocate_exact_size(egui::vec2(width, height), sense);
    if enabled {
        response = response.on_hover_cursor(egui::CursorIcon::PointingHand);
    }
    response.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::Role::Button,
            enabled,
            format!("{}. {line}", kind.display_name()),
        )
    });
    let base = if ui.visuals().dark_mode {
        palette.surface
    } else {
        palette.bg
    };
    ui::row_backdrop(
        ui,
        response.id,
        rect,
        base,
        false,
        enabled && (response.hovered() || response.has_focus()),
    );
    let corner = egui::CornerRadius::same(radius::ROW);
    let line_ink = if response.has_focus() {
        palette.accent
    } else {
        palette.border_strong
    };
    ui.painter().rect_stroke(
        rect,
        corner,
        egui::Stroke::new(1.0, line_ink),
        egui::StrokeKind::Inside,
    );
    let inner = rect.shrink2(theme::ROW_INSET);
    let tile = egui::Rect::from_min_size(
        egui::pos2(inner.left(), inner.center().y - theme::TILE_SIDE * 0.5),
        egui::vec2(theme::TILE_SIDE, theme::TILE_SIDE),
    );
    ui::paint_protocol_tile(ui, tile, ProtocolId::primary(kind), None);
    let left = tile.right() + space::M;
    let top = inner.center().y - text_height * 0.5;
    let name_height = name.size().y;
    ui.painter()
        .galley(egui::pos2(left, top), name, palette.text);
    ui.painter().galley(
        egui::pos2(left, top + name_height + 2.0),
        caption,
        palette.text2,
    );
    if enabled {
        icons::chevron_right(
            ui.painter(),
            egui::pos2(inner.right() - ARROW * 0.5, inner.center().y),
            ARROW,
            palette.text3,
        );
    }
    enabled && response.clicked()
}

#[cfg(test)]
mod tests {
    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable;
    use thinwire_core::TelegramIntent;
    use thinwire_core::secrets::SecretStore;
    use thinwire_core::settings::Settings;
    use thinwire_core::state::test_support::{show_only, show_protocol};
    use thinwire_core::state::{AuthScreen, Snapshot};
    use thinwire_protocol::{AdapterEvent, HelperState};

    use super::*;
    use crate::app::ui::Hints;

    struct WelcomeUi {
        state: Snapshot,
        store: SecretStore,
        settings: Settings,
        hints: Hints,
        sent: Vec<Intent>,
    }

    fn harness(protocols: &[ProtocolId]) -> Harness<'static, WelcomeUi> {
        let store = SecretStore::memory();
        let mut state = Snapshot::new();
        state.poll_resume(&store);
        show_only(&mut state, &[]);
        for protocol in protocols {
            show_protocol(&mut state, *protocol);
        }
        let ui = WelcomeUi {
            state,
            store,
            settings: Settings::in_memory(),
            hints: Hints::default(),
            sent: Vec::new(),
        };
        Harness::builder()
            .with_size(egui::vec2(800.0, 700.0))
            .build_ui_state(
                |ui, app: &mut WelcomeUi| {
                    theme::install(ui.ctx());
                    if !ui.style().text_styles.contains_key(&theme::row_title()) {
                        return;
                    }
                    let view = View::from_parts(&app.state, &app.store, &app.settings);
                    let mut player = crate::app::audio::Player::new();
                    crate::app::ui::draw(ui, &view, &mut app.hints, &mut player, &mut app.sent);
                },
                ui,
            )
    }

    fn status(state: &mut Snapshot, protocol: ProtocolId, status: AdapterStatus) {
        state.apply(AdapterEvent::Status {
            protocol,
            status,
            detail: "A detail for the log.".into(),
        });
    }

    #[test]
    fn a_click_on_a_service_starts_its_login() {
        let mut harness = harness(&ProtocolId::ALL);
        harness.run();
        // The list is what Add account opens.
        assert!(harness.query_by_label("Add account").is_none());
        assert!(harness.query_by_label("All chats").is_none());
        harness.get_by_label("Settings");
        assert!(
            harness
                .query_by_label(thinwire_core::state::TELEGRAM_STUB_UNTIL_READY)
                .is_none()
        );
        for (name, intent) in [
            ("Telegram.", Intent::AddAccount(ProtocolKind::Telegram)),
            ("WhatsApp.", Intent::AddAccount(ProtocolKind::WhatsApp)),
            ("Signal.", Intent::AddAccount(ProtocolKind::Signal)),
            ("Slack.", Intent::Slack(SlackIntent::Connect)),
        ] {
            harness.state_mut().sent.clear();
            harness.get_by_label_contains(name).click();
            harness.run();
            assert_eq!(harness.state().sent, [intent], "{name}");
        }
    }

    #[test]
    fn enter_starts_only_the_service_with_the_focus() {
        let mut harness = harness(&ProtocolId::ALL);
        harness.run();
        harness.key_press(egui::Key::Enter);
        harness.run();
        assert!(harness.state().sent.is_empty(), "no service has the focus");
        harness.get_by_label_contains("WhatsApp.").focus();
        harness.run();
        harness.key_press(egui::Key::Enter);
        harness.run();
        assert_eq!(
            harness.state().sent,
            [Intent::AddAccount(ProtocolKind::WhatsApp)]
        );
    }

    #[test]
    fn discord_shows_the_steps_and_sends_nothing() {
        let mut harness = harness(&ProtocolId::ALL);
        harness.run();
        let steps = discord_token_steps(ProtocolId::Discord);
        assert!(harness.query_by_label(&steps).is_none());
        harness.get_by_label_contains("Discord.").click();
        harness.run();
        harness.get_by_label(&steps);
        assert!(harness.state().sent.is_empty());
    }

    #[test]
    fn slack_waits_for_the_browser_and_a_click_cancels() {
        let mut harness = harness(&ProtocolId::ALL);
        status(
            &mut harness.state_mut().state,
            ProtocolId::Slack,
            AdapterStatus::Connecting,
        );
        harness.run();
        harness
            .get_by_label_contains("Approve the install in your browser.")
            .click();
        harness.run();
        assert_eq!(harness.state().sent, [Intent::Slack(SlackIntent::Cancel)]);
        status(
            &mut harness.state_mut().state,
            ProtocolId::Slack,
            AdapterStatus::Error,
        );
        harness.run();
        harness.get_by_label_contains("Slack did not connect.");
        assert!(harness.query_by_label_contains("for the log").is_none());
    }

    #[test]
    fn a_missing_helper_turns_its_service_off() {
        let mut harness = harness(&ProtocolId::ALL);
        harness.state_mut().state.apply(AdapterEvent::Helper {
            protocol: ProtocolId::Signal,
            state: HelperState::Missing,
        });
        harness.run();
        harness
            .get_by_label_contains("Signal helper missing. Reinstall thinwire.")
            .click();
        harness.run();
        assert!(harness.state().sent.is_empty());
    }

    /// The default build has the same screen, with one row. Enter starts it,
    /// one time, with and without the focus on the row.
    #[test]
    fn a_build_with_one_service_has_the_same_screen() {
        let mut harness = harness(&[ProtocolId::Telegram]);
        harness.run();
        harness.get_by_label("Welcome to thinwire");
        assert!(harness.query_by_label_contains("WhatsApp").is_none());
        harness.key_press(egui::Key::Enter);
        harness.run();
        assert_eq!(
            harness.state().sent,
            [Intent::Key(thinwire_core::AuthKey::Enter)]
        );
        harness.state_mut().sent.clear();
        harness.get_by_label_contains("Telegram.").focus();
        harness.run();
        harness.key_press(egui::Key::Enter);
        harness.run();
        assert_eq!(
            harness.state().sent,
            [Intent::AddAccount(ProtocolKind::Telegram)]
        );
    }

    /// Back and Esc leave the login, on each service that has a screen.
    #[test]
    fn back_and_escape_leave_the_login() {
        #[cfg_attr(
            not(any(feature = "whatsapp-web", feature = "signal-local")),
            expect(unused_mut)
        )]
        let mut logins = vec![(
            Intent::Telegram(TelegramIntent::Cancel),
            (|state, _| state.auth = AuthScreen::TelegramPhone) as fn(&mut Snapshot, &SecretStore),
        )];
        #[cfg(feature = "whatsapp-web")]
        logins.push((
            Intent::WhatsApp(thinwire_core::WhatsAppIntent::CloseGate),
            |state, store| state.open_login(ProtocolId::WhatsApp, store),
        ));
        #[cfg(feature = "signal-local")]
        logins.push((
            Intent::Signal(thinwire_core::SignalIntent::CloseGate),
            |state, store| state.open_login(ProtocolId::Signal, store),
        ));
        for (intent, open) in logins {
            let mut harness = harness(&ProtocolId::ALL);
            {
                let app = harness.state_mut();
                open(&mut app.state, &app.store);
            }
            harness.run();
            harness.state_mut().sent.clear();
            harness.get_by_label("Back").click();
            harness.run();
            assert_eq!(harness.state().sent, std::slice::from_ref(&intent));
            harness.state_mut().sent.clear();
            harness.key_press(egui::Key::Escape);
            harness.run();
            let sent = &harness.state().sent;
            let left = match intent {
                // The core cancels the login for this key.
                Intent::Telegram(_) => [Intent::Key(thinwire_core::AuthKey::Escape)],
                other => [other],
            };
            assert_eq!(*sent, left);
        }
    }

    /// Settings is on each login screen, at one place. Esc closes its menu
    /// and stays on the login.
    #[test]
    fn settings_stays_on_each_login_and_escape_closes_only_its_menu() {
        type Open = fn(&mut Snapshot, &SecretStore);
        #[cfg_attr(
            not(any(feature = "whatsapp-web", feature = "signal-local")),
            expect(unused_mut)
        )]
        let mut logins: Vec<Open> = vec![|state, _| state.auth = AuthScreen::TelegramPhone];
        #[cfg(feature = "whatsapp-web")]
        logins.push(|state, store| state.open_login(ProtocolId::WhatsApp, store));
        #[cfg(feature = "signal-local")]
        logins.push(|state, store| state.open_login(ProtocolId::Signal, store));
        for width in [1100.0, 440.0] {
            for (index, open) in logins.iter().enumerate() {
                let mut harness = harness(&ProtocolId::ALL);
                harness.set_size(egui::vec2(width, 760.0));
                harness.run();
                let place = harness.get_by_label("Settings").rect();
                {
                    let app = harness.state_mut();
                    open(&mut app.state, &app.store);
                }
                harness.run();
                let settings = harness.get_by_label("Settings").rect();
                assert!(
                    (settings.min - place.min).length() < 1.0,
                    "{width} {index}: {settings:?} {place:?}"
                );
                harness.get_by_label("Settings").click();
                harness.run();
                harness.get_by_label("Check for Updates");
                // Behind a gate, Advanced would open a screen that is hidden.
                assert_eq!(
                    harness.query_by_label("Advanced").is_some(),
                    index == 0,
                    "{width} {index}"
                );
                harness.state_mut().sent.clear();
                harness.key_press(egui::Key::Escape);
                harness.run();
                assert!(harness.query_by_label("Check for Updates").is_none());
                assert!(harness.state().sent.is_empty(), "{width} {index}");
                harness.key_press(egui::Key::Escape);
                harness.run();
                assert_eq!(harness.state().sent.len(), 1, "{width} {index}");
            }
        }
    }

    /// Settings is never on a service, in a wide and in a narrow window.
    #[test]
    fn settings_is_clear_of_the_services() {
        for width in [1100.0, 800.0, 600.0, 440.0] {
            let mut harness = harness(&ProtocolId::ALL);
            harness.set_size(egui::vec2(width, 760.0));
            harness.run();
            let settings = harness.get_by_label("Settings").rect();
            assert!(settings.bottom() <= 760.0, "{width}");
            for name in ["Telegram.", "Signal."] {
                let row = harness.get_by_label_contains(name).rect();
                assert!(!row.intersects(settings), "{width}: {name}");
            }
        }
    }

    /// Each service has the same login card: the title and the step are at
    /// the same place in it.
    #[cfg(all(feature = "whatsapp-web", feature = "signal-local"))]
    #[test]
    fn every_login_has_the_same_card() {
        type Open = fn(&mut Snapshot, &SecretStore);
        let logins: [(&str, Open); 3] = [
            ("Step 1 of 3 · Phone", |state, _| {
                state.auth = AuthScreen::TelegramPhone;
            }),
            ("Step 1 of 2 · Risk", |state, store| {
                state.open_login(ProtocolId::WhatsApp, store);
            }),
            ("Step 1 of 2 · Risk", |state, store| {
                state.open_login(ProtocolId::Signal, store);
            }),
        ];
        let mut lefts = Vec::new();
        for (caption, open) in logins {
            let mut harness = harness(&ProtocolId::ALL);
            {
                let app = harness.state_mut();
                open(&mut app.state, &app.store);
            }
            harness.run_steps(4);
            let step = harness.get_by_label(caption).rect();
            let back = harness.get_by_label("Back").rect();
            assert!(step.left() > 200.0, "{caption}: in the middle");
            // The caption goes after one segment for each step.
            let segments: f32 = if caption.contains("of 3") { 3.0 } else { 2.0 };
            lefts.push((step.left() - segments * 26.0, back.left()));
        }
        for left in &lefts {
            assert!((left.0 - lefts[0].0).abs() < 1.0, "{lefts:?}");
            assert!((left.1 - lefts[0].1).abs() < 1.0, "{lefts:?}");
        }
    }
}
