//! Full-screen experimental Signal notice.
//!
//! Compiled only with `signal-local`. The provisioning URL is unreachable
//! until the notice is accepted. The client runs in the Signal helper
//! process (ADR 0013). The helper starts after that acceptance. A saved
//! acceptance of the same notice copy starts the helper at the next launch.

use eframe::egui;

use super::theme::{self, space};
use super::ui::note_box;
use super::{login, pairing_qr};
use thinwire_core::signal_notice::{
    SIGNAL_NOTICE_ACCEPT, SIGNAL_NOTICE_HEADING, SIGNAL_NOTICE_HELPER, SIGNAL_NOTICE_NO_URL,
    SIGNAL_NOTICE_RISK,
};
use thinwire_core::state::{SignalScreen, Snapshot};
use thinwire_core::{Intent, ProtocolId, SignalIntent, View};
use thinwire_protocol::ProtocolKind;

/// Start of the link flow, in the middle column. The full notice is the next
/// step. With no helper program there is no button: the account row already
/// says to reinstall (ADR 0013 decision 6).
pub(crate) fn link_offer(ui: &mut egui::Ui, snapshot: &Snapshot, out: &mut Vec<Intent>) {
    if !snapshot.pane.protocol.is(ProtocolKind::Signal) || !snapshot.signal_linking_available() {
        return;
    }
    let linked = snapshot
        .accounts
        .iter()
        .any(|row| row.caps.id.is(ProtocolKind::Signal) && row.linked());
    if linked || snapshot.helper_missing(ProtocolId::Signal) {
        return;
    }
    ui.add_space(8.0);
    if ui.button("Link").clicked() {
        out.push(Intent::Signal(SignalIntent::OpenNotice));
    }
}

/// Why the Signal entry is disabled.
const HELPER_MISSING_REASON: &str = "Needs the Signal helper. Reinstall thinwire.";

/// Step line over the QR image.
const SCAN_STEP: &str = "On your phone, open Signal > Settings > Linked devices > Link a new device, then scan this code.";

/// Shown directly under the QR image. The address in it is not drawn.
const QR_WARNING: &str = "Scan this code only with your own phone. It links this app to the Signal account that scans it.";

/// Starts the link again, after one that stopped.
const SHOW_QR: &str = "Show a QR code";

pub(crate) fn draw(ui: &mut egui::Ui, snapshot: &View<'_>, out: &mut Vec<Intent>) {
    let linking = snapshot.signal_screen == SignalScreen::Link;
    if !linking || snapshot.signal_qr.is_none() {
        pairing_qr::forget_pairing_qr(ui.ctx(), pairing_qr::SIGNAL_QR);
    }
    let left = login::window(ui, ("signal-login", linking), |ui, room| {
        login::card(ui, room, |ui| {
            if linking {
                link_screen(ui, snapshot, out);
            } else {
                notice(ui, out);
            }
        });
    });
    // Back and Esc leave each step. On the last one they also stop the
    // linking.
    if left {
        out.push(Intent::Signal(if linking {
            SignalIntent::CancelLink
        } else {
            SignalIntent::CloseGate
        }));
    }
}

/// An accepted notice goes on to the QR code: there is nothing to choose
/// between the two.
fn notice(ui: &mut egui::Ui, out: &mut Vec<Intent>) {
    login::header(
        ui,
        ProtocolKind::Signal,
        SIGNAL_NOTICE_HEADING,
        Some(login::Step {
            now: 1,
            of: 2,
            caption: "Step 1 of 2 · Risk",
        }),
    );
    ui.add_space(space::M);
    note_box(ui, theme::palette(ui).warn, SIGNAL_NOTICE_RISK);
    ui.add_space(space::M);
    login::text(ui, SIGNAL_NOTICE_HELPER);
    ui.add_space(space::S);
    login::small(ui, SIGNAL_NOTICE_NO_URL);
    if login::primary(ui, SIGNAL_NOTICE_ACCEPT, true) {
        out.push(Intent::Signal(SignalIntent::AcknowledgeNotice));
        out.push(Intent::Signal(SignalIntent::BeginLink));
    }
}

fn link_screen(ui: &mut egui::Ui, snapshot: &Snapshot, out: &mut Vec<Intent>) {
    login::header(
        ui,
        ProtocolKind::Signal,
        "Add Signal account",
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
    // With no helper program no link can start. The core refuses it too.
    // Show the reason with the disabled button.
    let missing = snapshot.helper_missing(ProtocolId::Signal);
    if missing {
        note_box(ui, theme::palette(ui).warn, HELPER_MISSING_REASON);
    }
    if let Some(qr) = &snapshot.signal_qr {
        login::text(ui, SCAN_STEP);
        ui.add_space(space::S);
        let _ = pairing_qr::show_pairing_qr(
            ui,
            pairing_qr::SIGNAL_QR,
            snapshot.signal_pairing_generation(),
            qr,
        );
        ui.add_space(space::S);
        note_box(ui, theme::palette(ui).warn, QR_WARNING);
    } else if !snapshot.signal_started && login::primary(ui, SHOW_QR, !missing) {
        out.push(Intent::Signal(SignalIntent::BeginLink));
    }
    login::helper_state(
        ui,
        snapshot.helper_notice(ProtocolId::Signal),
        (snapshot.signal_started && snapshot.signal_qr.is_none()).then_some("Waiting for Signal…"),
    );
}
