//! Full-screen experimental WhatsApp gate.
//!
//! Compiled only with `whatsapp-web`. The QR and pair screen is unreachable
//! until the ban acknowledgement. This is not a supported messenger. The
//! client runs in the WhatsApp helper process (ADR 0013), which starts only
//! after that acknowledgement.

use eframe::egui::{self, RichText};
use thinwire_protocol::CRITIC_RISK_BULLETS;

use super::theme::{self, space};
use super::ui::note_box;
use super::{login, pairing_qr};
use thinwire_core::state::{Snapshot, WhatsAppScreen};
use thinwire_core::{Intent, ProtocolId, SecretText, View, WhatsAppIntent};
use thinwire_protocol::ProtocolKind;

/// Start of the link flow, in the middle column. The full notice is the next
/// step. With no helper program there is no button: the account row already
/// says to reinstall (ADR 0013 decision 6).
pub(crate) fn link_offer(ui: &mut egui::Ui, snapshot: &Snapshot, out: &mut Vec<Intent>) {
    if !snapshot.pane.protocol.is(ProtocolKind::WhatsApp) || !snapshot.whatsapp_pairing_available()
    {
        return;
    }
    let linked = snapshot
        .accounts
        .iter()
        .any(|row| row.caps.id.is(ProtocolKind::WhatsApp) && row.linked());
    if linked || snapshot.helper_missing(ProtocolId::WhatsApp) {
        return;
    }
    ui.add_space(8.0);
    if ui.button("Link").clicked() {
        out.push(Intent::WhatsApp(WhatsAppIntent::OpenRiskGate));
    }
}

/// Why the pair screen cannot start when the helper program is missing.
const HELPER_MISSING_REASON: &str = "Needs the WhatsApp helper. Reinstall thinwire.";

/// Ban-risk heading from the gate. The pair screen repeats it under the QR.
const BAN_HEADING: &str = "WhatsApp: unofficial, ban risk";

/// Ban-risk line from the gate. The pair screen repeats it under the QR.
const BAN_WARN: &str = "Unofficial linked-device pairing can get a personal account banned. This is not a supported messenger.";

/// Shown directly under the QR image. The payload itself is not drawn.
const QR_WARNING: &str = "Scan this code only with your own phone. It links this app to the WhatsApp account that scans it.";

/// Opens the phone pair-code field. The ban gate stays accepted.
const PHONE_LINK: &str = "Link with phone number instead";

/// Step line under which the QR image is centered.
const SCAN_STEP: &str =
    "On your phone, open WhatsApp > Linked devices > Link a device, then scan this code.";

/// Replaces the QR image after `PairingQrCodesExhausted`.
const QR_EXPIRED: &str = "This code expired.";

/// Starts a new pairing after the codes are used up.
const QR_NEW_CODE: &str = "Get new code";

/// Where the pair code goes on the phone.
const CODE_STEP: &str = "On your phone, open WhatsApp > Linked devices > Link a device > Link with phone number instead, then type this code.";

/// The phone field, for a pair code.
const PHONE_STEP: &str =
    "Your WhatsApp phone number, with the country code. You get a code to type on your phone.";

/// Starts a pairing with the number of the phone field.
const GET_CODE: &str = "Get a code";

/// Starts a pairing with no phone number.
const SHOW_QR: &str = "Show a QR code";

/// What the screen shows now.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
enum Step {
    Risk,
    Phone,
    Waiting,
    Scan,
    Expired,
    Code,
}

fn step(snapshot: &Snapshot) -> Step {
    if snapshot.whatsapp_screen != WhatsAppScreen::Pair {
        Step::Risk
    } else if snapshot.whatsapp_pair_code.is_some() {
        Step::Code
    } else if snapshot.whatsapp_qr_exhausted {
        Step::Expired
    } else if snapshot.whatsapp_qr.is_some() {
        Step::Scan
    } else if snapshot.whatsapp_started {
        Step::Waiting
    } else {
        Step::Phone
    }
}

pub(crate) fn draw(ui: &mut egui::Ui, snapshot: &View<'_>, out: &mut Vec<Intent>) {
    let step = step(snapshot);
    if step != Step::Scan {
        // No old code stays, and none is behind the risk gate.
        pairing_qr::forget_pairing_qr(ui.ctx(), pairing_qr::WHATSAPP_QR);
    }
    let opened = login::changed(ui, egui::Id::unique("whatsapp-last-step"), step);
    let left = login::window(ui, ("whatsapp-login", step), |ui, room| {
        login::card(ui, room, |ui| {
            if step == Step::Risk {
                risk_gate(ui, out);
            } else {
                pair_screen(ui, snapshot, step, opened, out);
            }
        });
    });
    // Back and Esc leave each step. After the risk gate they also stop the
    // pairing.
    if left {
        out.push(Intent::WhatsApp(if step == Step::Risk {
            WhatsAppIntent::CloseGate
        } else {
            WhatsAppIntent::CancelLink
        }));
    }
}

/// An accepted risk goes on to the QR code: there is nothing to choose
/// between the two.
fn risk_gate(ui: &mut egui::Ui, out: &mut Vec<Intent>) {
    login::header(
        ui,
        ProtocolKind::WhatsApp,
        BAN_HEADING,
        Some(login::Step {
            now: 1,
            of: 2,
            caption: "Step 1 of 2 · Risk",
        }),
    );
    ui.add_space(space::M);
    note_box(ui, theme::palette(ui).warn, BAN_WARN);
    ui.add_space(space::M);
    for bullet in CRITIC_RISK_BULLETS {
        login::text(ui, bullet);
        ui.add_space(space::S);
    }
    login::small(ui, "No QR code and no pair code are shown on this screen.");
    if login::primary(ui, "I understand — this can ban my account", true) {
        out.push(Intent::WhatsApp(WhatsAppIntent::AcknowledgeRisk));
        out.push(Intent::WhatsApp(WhatsAppIntent::BeginLink));
    }
}

fn pair_screen(
    ui: &mut egui::Ui,
    snapshot: &Snapshot,
    step: Step,
    opened: bool,
    out: &mut Vec<Intent>,
) {
    login::header(
        ui,
        ProtocolKind::WhatsApp,
        "Add WhatsApp account",
        Some(login::Step {
            now: 2,
            of: 2,
            caption: "Step 2 of 2 · Link",
        }),
    );
    ui.add_space(space::M);
    if let Some(error) = &snapshot.error {
        login::problem(ui, error);
        ui.add_space(space::S);
    }
    // With no helper program no pairing can start. The core refuses it
    // too. Show the reason with the disabled button.
    let missing = snapshot.helper_missing(ProtocolId::WhatsApp);
    if missing {
        note_box(ui, theme::palette(ui).warn, HELPER_MISSING_REASON);
        ui.add_space(space::S);
    }
    match step {
        Step::Risk | Step::Waiting => {}
        Step::Phone => phone_form(ui, snapshot, missing, opened, out),
        Step::Scan => {
            if let Some(qr) = snapshot.whatsapp_qr.as_deref() {
                scan(ui, snapshot, qr, out);
            }
        }
        Step::Expired => {
            login::text(ui, QR_EXPIRED);
            if login::primary(ui, QR_NEW_CODE, !missing) {
                out.push(Intent::WhatsApp(WhatsAppIntent::BeginLink));
            }
            phone_link(ui, out);
        }
        Step::Code => {
            if let Some(code) = &snapshot.whatsapp_pair_code {
                login::text(ui, CODE_STEP);
                ui.add_space(space::M);
                ui.vertical_centered(|ui| {
                    ui.label(RichText::new(code).monospace().size(28.0).strong());
                });
            }
        }
    }
    login::helper_state(
        ui,
        snapshot.helper_notice(ProtocolId::WhatsApp),
        (step == Step::Waiting).then_some("Waiting for WhatsApp…"),
    );
}

/// The number for a pair code, or a QR code with no number.
fn phone_form(
    ui: &mut egui::Ui,
    snapshot: &Snapshot,
    missing: bool,
    opened: bool,
    out: &mut Vec<Intent>,
) {
    login::text(ui, PHONE_STEP);
    let id = egui::Id::unique("whatsapp-phone-field");
    let enter = ui.memory(|memory| memory.has_focus(id))
        && ui.input(|input| input.key_pressed(egui::Key::Enter));
    if let Some(value) = login::field(
        ui,
        id,
        &snapshot.whatsapp_phone,
        "Phone number for a pair code",
        opened,
        |text| egui::TextEdit::singleline(text).hint_text("15551234567"),
    ) {
        out.push(Intent::WhatsApp(WhatsAppIntent::SetPhone(SecretText::new(
            value,
        ))));
    }
    if let Some(note) = snapshot.whatsapp_phone_note {
        note_box(ui, theme::palette(ui).warn, note);
    }
    let ready = !missing && !snapshot.whatsapp_phone.trim().is_empty();
    if login::primary(ui, GET_CODE, ready) || (enter && ready) {
        out.push(Intent::WhatsApp(WhatsAppIntent::BeginLink));
    }
    if !missing && ui.link(SHOW_QR).clicked() {
        // A number in the field asks for a pair code.
        out.push(Intent::WhatsApp(WhatsAppIntent::SetPhone(SecretText::new(
            String::new(),
        ))));
        out.push(Intent::WhatsApp(WhatsAppIntent::BeginLink));
    }
}

/// The payload can wrap as several `2@` lines. It is one string. The image
/// encodes that whole string. The text is not drawn and not logged.
fn scan(ui: &mut egui::Ui, snapshot: &Snapshot, qr: &str, out: &mut Vec<Intent>) {
    login::text(ui, SCAN_STEP);
    ui.add_space(space::S);
    match pairing_qr::show_pairing_qr(
        ui,
        pairing_qr::WHATSAPP_QR,
        snapshot.whatsapp_pairing_generation(),
        qr,
    ) {
        pairing_qr::PairingQr::Shown => {
            ui.add_space(space::S);
            note_box(ui, theme::palette(ui).warn, QR_WARNING);
            phone_link(ui, out);
        }
        // The payload does not fit. The weak line is already drawn.
        // Do not draw the payload text.
        pairing_qr::PairingQr::TooLarge => {
            if login::primary(ui, PHONE_LINK, true) {
                out.push(Intent::WhatsApp(WhatsAppIntent::LinkWithPhone));
            }
        }
    }
    ui.add_space(space::S);
    login::small(ui, BAN_HEADING);
    login::small(ui, BAN_WARN);
}

/// The way to the phone pair code. It is less than the QR code.
fn phone_link(ui: &mut egui::Ui, out: &mut Vec<Intent>) {
    ui.add_space(space::XS);
    if ui.link(PHONE_LINK).clicked() {
        out.push(Intent::WhatsApp(WhatsAppIntent::LinkWithPhone));
    }
}

#[cfg(test)]
mod tests {
    use eframe::egui::accesskit::Role;
    use egui_kittest::Harness;
    use egui_kittest::kittest::{By, Queryable};
    use thinwire_core::secrets::SecretStore;
    use thinwire_core::settings::Settings;
    use thinwire_core::state::Snapshot;
    use thinwire_core::{Intent, SecretText, View, WhatsAppIntent};
    use thinwire_protocol::{
        AccountState, AdapterEvent, AdapterStatus, ProtocolId, RedactedPairingSecret,
        WHATSAPP_QR_EXHAUSTED, WhatsAppPhoneVault,
    };

    use super::{
        BAN_HEADING, BAN_WARN, CODE_STEP, GET_CODE, PHONE_LINK, PHONE_STEP, QR_EXPIRED,
        QR_NEW_CODE, QR_WARNING, SCAN_STEP, SHOW_QR,
    };
    use crate::app::pairing_qr::{self, QR_IMAGE_LABEL};
    use crate::app::theme;

    /// One payload that wraps as two `2@` lines. The screen encodes all of it.
    const PAYLOAD: &str = "2@alpha-line-of-the-same-pairing-payload-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n2@beta-line-of-the-same-pairing-payload-bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    struct PairUi {
        snapshot: Snapshot,
        phone: WhatsAppPhoneVault,
        store: SecretStore,
        settings: Settings,
        intents: Vec<Intent>,
    }

    impl PairUi {
        fn risk_gate() -> Self {
            let mut snapshot = Snapshot::new();
            snapshot.open_whatsapp_risk_gate();
            Self {
                snapshot,
                phone: WhatsAppPhoneVault::new(),
                store: SecretStore::memory(),
                settings: Settings::in_memory(),
                intents: Vec::new(),
            }
        }

        fn show_payload(&mut self, payload: &str) {
            self.snapshot.acknowledge_whatsapp_risk();
            self.snapshot.begin_whatsapp_link(&self.phone);
            let generation = self.snapshot.whatsapp_pairing_generation();
            self.snapshot.apply(AdapterEvent::WhatsAppQr {
                code: RedactedPairingSecret::new(payload),
                generation,
            });
        }

        fn exhaust(&mut self) {
            // The helper reports Linking, then the used-up codes, then Unlinked.
            self.snapshot.apply(AdapterEvent::Account {
                protocol: ProtocolId::WhatsApp,
                state: AccountState::Linking,
            });
            self.snapshot.apply(AdapterEvent::Status {
                protocol: ProtocolId::WhatsApp,
                status: AdapterStatus::Error,
                detail: WHATSAPP_QR_EXHAUSTED.into(),
            });
            self.snapshot.apply(AdapterEvent::Account {
                protocol: ProtocolId::WhatsApp,
                state: AccountState::Unlinked,
            });
        }

        fn restart(&mut self) -> u64 {
            let before = self.snapshot.whatsapp_pairing_generation();
            self.snapshot.begin_whatsapp_link(&self.phone);
            let generation = self.snapshot.whatsapp_pairing_generation();
            assert_ne!(generation, before, "Get new code starts a new pairing");
            assert!(!self.snapshot.whatsapp_qr_exhausted);
            generation
        }

        fn open_phone_link(&mut self) {
            let Self {
                snapshot, phone, ..
            } = self;
            snapshot.open_whatsapp_phone_link(phone);
        }

        fn begin(&mut self) {
            let Self {
                snapshot, phone, ..
            } = self;
            snapshot.begin_whatsapp_link(phone);
        }
    }

    fn draw_gate(ui: &mut egui::Ui, state: &mut PairUi) {
        theme::install(ui.ctx());
        // The text styles come with the next pass.
        if !ui.style().text_styles.contains_key(&theme::display()) {
            return;
        }
        let view = View::from_parts(&state.snapshot, &state.store, &state.settings);
        super::draw(ui, &view, &mut state.intents);
    }

    fn image_rects(harness: &Harness<'_, PairUi>) -> Vec<egui::Rect> {
        harness
            .query_all(By::new().role(Role::Image).label(QR_IMAGE_LABEL))
            .map(|node| node.rect())
            .collect()
    }

    /// The pair screen draws one QR image for the whole payload, never the
    /// payload text. After the codes are used up, the image is replaced by
    /// "This code expired." and "Get new code".
    #[test]
    fn the_pair_screen_shows_one_qr_and_replaces_it_when_the_code_expires() {
        let mut harness = Harness::builder()
            .with_size(egui::vec2(720.0, 1100.0))
            .build_ui_state(draw_gate, PairUi::risk_gate());
        harness.run_steps(2);
        harness.get_by_label("No QR code and no pair code are shown on this screen.");
        harness.get_by_label_contains("can get a personal account banned");
        assert!(
            image_rects(&harness).is_empty(),
            "the risk gate has no QR image"
        );
        assert!(harness.query_by_label_contains("2@").is_none());

        harness.state_mut().show_payload(PAYLOAD);
        harness.run_steps(2);
        let step = harness.get_by_label(SCAN_STEP).rect();
        let images = image_rects(&harness);
        assert_eq!(images.len(), 1, "one image for the whole payload");
        let image = images[0];
        assert!(
            image.top() + 1.0 >= step.bottom(),
            "the QR is under the step line"
        );
        let warning = harness.get_by_label(QR_WARNING).rect();
        assert!(
            warning.top() + 1.0 >= image.bottom(),
            "the warning is directly under the QR"
        );
        let ban = harness.get_by_label(BAN_WARN).rect();
        assert!(
            ban.top() + 1.0 >= warning.bottom(),
            "the ban-risk line is under the QR"
        );
        harness.get_by_label(BAN_HEADING);
        let mid = harness.ctx.content_rect().center().x;
        assert!(
            (image.center().x - mid).abs() < 8.0,
            "the QR is centered, image {} window {mid}",
            image.center().x
        );
        assert!(
            (image.width() - pairing_qr::DISPLAY_SIDE).abs() < 1.0
                && (image.height() - pairing_qr::DISPLAY_SIDE).abs() < 1.0,
            "the QR uses the Signal size"
        );
        assert!(harness.query_by_label(PAYLOAD).is_none());
        assert!(harness.query_by_label_contains("2@alpha-line").is_none());
        assert!(harness.query_by_label_contains("2@beta-line").is_none());
        assert!(harness.query_by_label(QR_EXPIRED).is_none());

        harness.run_steps(3);
        assert_eq!(
            image_rects(&harness).len(),
            1,
            "later frames keep the one image"
        );

        harness.state_mut().exhaust();
        harness.run_steps(2);
        assert!(
            image_rects(&harness).is_empty(),
            "the expired code is not an image"
        );
        harness.get_by_label(QR_EXPIRED);
        assert!(
            harness.query_by_label(QR_WARNING).is_none(),
            "the expired state has no warning"
        );
        assert!(harness.query_by_label(SCAN_STEP).is_none());
        assert!(harness.query_by_label_contains("2@").is_none());
        assert!(harness.query_by_label(PAYLOAD).is_none());

        harness.state_mut().intents.clear();
        harness
            .get_by_role_and_label(Role::Button, QR_NEW_CODE)
            .click();
        harness.run_steps(1);
        assert_eq!(
            harness.state().intents,
            vec![Intent::WhatsApp(WhatsAppIntent::BeginLink)]
        );
        let generation = harness.state_mut().restart();
        harness
            .state_mut()
            .snapshot
            .apply(AdapterEvent::WhatsAppQr {
                code: RedactedPairingSecret::new("2@fresh-code"),
                generation,
            });
        harness.run_steps(2);
        assert_eq!(image_rects(&harness).len(), 1, "the new code is one image");
        assert!(harness.query_by_label(QR_EXPIRED).is_none());
        assert!(harness.query_by_label_contains("2@fresh-code").is_none());
        harness.get_by_label(SCAN_STEP);
    }

    /// "Link with phone number instead" leaves the QR, keeps the accepted ban
    /// gate, and the existing phone field can start a pair-code pairing.
    #[test]
    fn the_phone_link_keeps_the_risk_gate_and_opens_the_pair_code_field() {
        use thinwire_core::state::WhatsAppScreen;
        use thinwire_protocol::AdapterCommand;

        let mut harness = Harness::builder()
            .with_size(egui::vec2(720.0, 1200.0))
            .build_ui_state(draw_gate, PairUi::risk_gate());
        harness.state_mut().show_payload(PAYLOAD);
        harness.run_steps(2);
        let image = image_rects(&harness)[0];
        let link = harness.get_by_role_and_label(Role::Link, PHONE_LINK).rect();
        assert!(
            link.top() + 1.0 >= image.bottom(),
            "the phone link is under the QR"
        );
        harness.state_mut().intents.clear();
        harness
            .get_by_role_and_label(Role::Link, PHONE_LINK)
            .click();
        harness.run_steps(1);
        assert_eq!(
            harness.state().intents,
            vec![Intent::WhatsApp(WhatsAppIntent::LinkWithPhone)]
        );

        {
            let state = harness.state_mut();
            state.open_phone_link();
            assert_eq!(state.snapshot.whatsapp_screen, WhatsAppScreen::Pair);
            assert!(state.snapshot.whatsapp_qr.is_none());
            assert!(!state.snapshot.whatsapp_started);
            assert!(
                state
                    .snapshot
                    .take_commands()
                    .iter()
                    .any(|command| matches!(command, AdapterCommand::WhatsAppCancelLink)),
                "the QR pairing stops"
            );
            state.snapshot.set_whatsapp_phone("15551234567".into());
            state.begin();
            assert_eq!(
                state.phone.phone().as_deref(),
                Some("15551234567"),
                "the pair-code path uses the phone field"
            );
            assert!(
                state
                    .snapshot
                    .take_commands()
                    .iter()
                    .any(|command| matches!(command, AdapterCommand::WhatsAppBeginLink { .. })),
                "the accepted ban gate still allows a pairing"
            );
            let generation = state.snapshot.whatsapp_pairing_generation();
            state.snapshot.apply(AdapterEvent::WhatsAppPairCode {
                code: RedactedPairingSecret::new("1234-5678"),
                generation,
            });
        }
        harness.run_steps(2);
        assert!(image_rects(&harness).is_empty(), "the QR stays off");
        harness.get_by_label(CODE_STEP);
        harness.get_by_label("1234-5678");
        assert!(harness.query_by_label(PAYLOAD).is_none());
        assert!(harness.query_by_label_contains("2@").is_none());
    }

    /// A payload that does not fit is not drawn as text. The phone link is
    /// the filled button under "Cannot show this QR code."
    #[test]
    fn a_payload_that_does_not_fit_hides_the_text_and_highlights_the_phone_link() {
        let mut payload = String::from("2@too-large-secret-");
        payload.extend(std::iter::repeat_n('a', 8_000));
        assert!(
            pairing_qr::provisioning_qr_image(&payload).is_none(),
            "the fixture does not fit in a QR code"
        );

        let mut harness = Harness::builder()
            .with_size(egui::vec2(720.0, 1100.0))
            .build_ui_state(draw_gate, PairUi::risk_gate());
        harness.state_mut().show_payload(&payload);
        harness.run_steps(2);

        assert!(image_rects(&harness).is_empty(), "no QR image");
        let message = harness.get_by_label(pairing_qr::QR_UNDRAWN).rect();
        let link = harness
            .get_by_role_and_label(Role::Button, PHONE_LINK)
            .rect();
        assert!(
            link.top() + 1.0 >= message.bottom(),
            "the phone link is under the message"
        );
        assert!(
            harness.query_by_label(QR_WARNING).is_none(),
            "the screenshot warning stays off"
        );
        assert!(harness.query_by_label(&payload).is_none());
        assert!(
            harness
                .query_by_label_contains("2@too-large-secret")
                .is_none()
        );
        assert!(harness.query_by_label_contains("show raw").is_none());
        assert!(harness.query_by_label("Copy").is_none());

        harness.state_mut().intents.clear();
        harness
            .get_by_role_and_label(Role::Button, PHONE_LINK)
            .click();
        harness.run_steps(1);
        assert_eq!(
            harness.state().intents,
            vec![Intent::WhatsApp(WhatsAppIntent::LinkWithPhone)]
        );
    }

    /// An accepted risk asks for the QR code at once.
    #[test]
    fn the_accepted_risk_goes_on_to_the_qr_code() {
        let mut harness = Harness::builder()
            .with_size(egui::vec2(720.0, 1100.0))
            .build_ui_state(draw_gate, PairUi::risk_gate());
        harness.run_steps(2);
        harness
            .get_by_role_and_label(Role::Button, "I understand — this can ban my account")
            .click();
        harness.run_steps(1);
        assert_eq!(
            harness.state().intents,
            [
                Intent::WhatsApp(WhatsAppIntent::AcknowledgeRisk),
                Intent::WhatsApp(WhatsAppIntent::BeginLink)
            ]
        );
        let state = harness.state_mut();
        state.snapshot.acknowledge_whatsapp_risk();
        state.begin();
        harness.run_steps(2);
        harness.get_by_label("Waiting for WhatsApp…");
        assert!(harness.query_by_label(PHONE_STEP).is_none());
    }

    /// The phone form: a number gives a pair code, and the QR code needs no
    /// number, also when the field has one.
    #[test]
    fn the_phone_form_asks_for_a_code_or_a_qr_code() {
        let mut ui = PairUi::risk_gate();
        ui.snapshot.acknowledge_whatsapp_risk();
        let mut harness = Harness::builder()
            .with_size(egui::vec2(720.0, 1100.0))
            .build_ui_state(draw_gate, ui);
        harness.run_steps(3);
        harness.get_by_label(PHONE_STEP);
        let begin = Intent::WhatsApp(WhatsAppIntent::BeginLink);
        harness
            .get_by_role_and_label(Role::Button, GET_CODE)
            .click();
        harness.key_press(egui::Key::Enter);
        harness.run_steps(2);
        assert!(!harness.state().intents.contains(&begin), "no number yet");

        harness
            .state_mut()
            .snapshot
            .set_whatsapp_phone("15551234567".into());
        harness.run_steps(2);
        harness
            .get_by_role_and_label(Role::Button, GET_CODE)
            .click();
        harness.run_steps(1);
        assert_eq!(harness.state().intents, std::slice::from_ref(&begin));

        harness.state_mut().intents.clear();
        harness.get_by_label(SHOW_QR).click();
        harness.run_steps(1);
        assert_eq!(
            harness.state().intents,
            [
                Intent::WhatsApp(WhatsAppIntent::SetPhone(SecretText::new(String::new()))),
                begin
            ]
        );
    }

    /// A pairing that failed says why, over the phone form.
    #[test]
    fn a_failed_pairing_says_why() {
        let mut ui = PairUi::risk_gate();
        ui.snapshot.acknowledge_whatsapp_risk();
        ui.begin();
        ui.snapshot.apply(AdapterEvent::Account {
            protocol: ProtocolId::WhatsApp,
            state: AccountState::Linking,
        });
        ui.snapshot.apply(AdapterEvent::Status {
            protocol: ProtocolId::WhatsApp,
            status: AdapterStatus::Error,
            detail: "An invented reason.".into(),
        });
        ui.snapshot.apply(AdapterEvent::Account {
            protocol: ProtocolId::WhatsApp,
            state: AccountState::Unlinked,
        });
        let mut harness = Harness::builder()
            .with_size(egui::vec2(720.0, 1100.0))
            .build_ui_state(draw_gate, ui);
        harness.run_steps(3);
        harness.get_by_label_contains("An invented reason.");
        harness.get_by_label(PHONE_STEP);
    }
}
