use eframe::egui;
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;
use thinwire_core::demo::Scenario;
use thinwire_core::{Core, Intent};
use thinwire_protocol::{CallHub, CallPhase, ProtocolId};
use tokio::runtime::Runtime;

use super::*;
use crate::app::ui::{self, Hints};

struct Shell {
    core: Core,
    call: CallWindow,
    sent: Vec<Intent>,
}

fn draw(ui: &mut egui::Ui, shell: &mut Shell) {
    theme::install(ui.ctx());
    if !ui.style().text_styles.contains_key(&theme::row_title()) {
        return;
    }
    let mut out = Vec::new();
    let mut player = crate::app::audio::Player::new();
    let view = shell.core.view();
    // `drive` without the ringtone and the devices.
    shell.call.follow(view.call());
    shell.call.publish(ui.ctx(), &view, view.call());
    let acts = std::mem::take(&mut lock(&shell.call.floating).acts);
    shell.call.apply(ui.ctx(), acts, &mut out);
    shell.call.bar(ui, &view, &mut out);
    ui::draw(ui, &view, &mut Hints::default(), &mut player, &mut out);
    shell.call.overlay(ui.ctx(), &view, &mut out);
    for intent in out {
        shell.sent.push(intent.clone());
        shell.core.dispatch(intent);
    }
}

fn shell(scenario: Scenario) -> (Runtime, Harness<'static, Shell>) {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("runtime");
    let shell = Shell {
        core: scenario.build(runtime.handle()),
        call: CallWindow::new(CallHub::default()),
        sent: Vec::new(),
    };
    let mut harness = Harness::builder()
        .with_size([900.0, 640.0])
        .build_ui_state(draw, shell);
    harness.run_steps(4);
    (runtime, harness)
}

fn phase(harness: &Harness<'_, Shell>) -> Option<CallPhase> {
    let view = harness.state().core.view();
    view.call().map(|call| call.update.phase)
}

/// A call rings over the chats. No device opens before the answer, and the
/// answer to a video call shows it in the whole window.
#[test]
fn a_ringing_call_is_a_bar_and_an_answer_opens_the_large_view() {
    let (_runtime, mut harness) = shell(Scenario::IncomingCall);
    harness.get_by_label("Incoming video call");
    harness.get_by_label("Decline");
    harness.get_by_label("Answer, camera off");
    assert!(harness.query_by_label("Mute microphone").is_none());
    harness.get_by_label("Answer with video").click();
    harness.run_steps(4);
    assert!(
        harness
            .state()
            .sent
            .contains(&Intent::AnswerCall { video: true })
    );
    assert_eq!(phase(&harness), Some(CallPhase::Connecting));
    harness.get_by_label("Connecting\u{2026}");
    harness.get_by_label("Small call view");
}

#[test]
fn decline_ends_the_ringing() {
    let (_runtime, mut harness) = shell(Scenario::IncomingCall);
    harness.get_by_label("Decline").click();
    harness.run_steps(4);
    assert_eq!(phase(&harness), None);
    assert!(harness.query_by_label("Decline").is_none());
}

/// Esc makes the call small and does not end it. The bar has every control.
#[test]
fn esc_makes_the_large_view_small() {
    let (_runtime, mut harness) = shell(Scenario::VideoCall);
    harness.get_by_label("Small call view");
    harness.key_press(egui::Key::Escape);
    harness.run_steps(4);
    assert!(harness.query_by_label("Small call view").is_none());
    assert_eq!(phase(&harness), Some(CallPhase::Active));
    harness.get_by_label("Mute microphone").click();
    harness.run_steps(2);
    harness.get_by_label("Turn off camera").click();
    harness.run_steps(2);
    let sent = &harness.state().sent;
    assert!(sent.contains(&Intent::SetCallMuted(true)));
    assert!(sent.contains(&Intent::SetCallCamera(false)));
    harness.get_by_label("Large call view").click();
    harness.run_steps(4);
    harness.get_by_label("Hang up").click();
    harness.run_steps(4);
    assert_eq!(phase(&harness), None);
}

/// The floating view is a window of its own (egui draws it inside the main
/// window in a test). Its clicks reach the core, and a close of it does not
/// end the call. The next video call floats too.
#[test]
fn a_call_floats_and_comes_back() {
    let (_runtime, mut harness) = shell(Scenario::VideoCall);
    harness.get_by_label("Float call").click();
    harness.run_steps(4);
    assert_eq!(harness.state().call.form, Form::Float);
    // The bar stays, so a window behind another one is not lost.
    harness.get_by_label("Close call window");
    let muted = Act::Ask(Intent::SetCallMuted(true));
    let floating = std::sync::Arc::clone(&harness.state().call.floating);
    assert!(lock(&floating).scene.is_some());
    lock(&floating).acts.extend([muted, Act::Show(Form::Bar)]);
    harness.run_steps(4);
    let shell = harness.state();
    assert!(shell.sent.contains(&Intent::SetCallMuted(true)));
    assert_eq!(shell.call.form, Form::Bar);
    assert_eq!(shell.call.big, Form::Float);
    assert_eq!(phase(&harness), Some(CallPhase::Active));
    assert!(lock(&floating).scene.is_none());
    // A close of the app takes the window away.
    let shell = harness.state_mut();
    shell.call.show(Form::Float);
    let view = shell.core.view();
    let ctx = egui::Context::default();
    let _ = shell.call.drive(&ctx, &view, false);
    assert_eq!(shell.call.shown, None);
    assert!(lock(&floating).scene.is_none());
}

/// The header of a chat offers a call only for an account that can call.
#[test]
fn the_header_offers_a_call_only_where_a_call_works() {
    let (_runtime, mut harness) = shell(Scenario::IncomingCall);
    harness.get_by_label("Decline").click();
    harness.run_steps(4);
    // The open chat is a Telegram chat.
    assert!(harness.query_by_label("Video call").is_none());
    let chat = "whatsapp:demo-noor".to_owned();
    for intent in [
        Intent::SelectProtocol(ProtocolId::WhatsApp),
        Intent::SelectConversation { id: chat.clone() },
    ] {
        harness.state_mut().core.dispatch(intent);
    }
    harness.run_steps(4);
    harness.get_by_label("Voice call");
    harness.get_by_label("Video call").click();
    harness.run_steps(2);
    assert!(harness.state().sent.contains(&Intent::StartCall {
        protocol: ProtocolId::WhatsApp,
        conversation_id: chat,
        video: true,
    }));
}

/// A Telegram call has sound only (ADR 0020): no view of it and no chat
/// header offers a camera.
#[test]
fn a_voice_only_call_offers_no_camera() {
    let (_runtime, mut harness) = shell(Scenario::VoiceCall);
    assert_eq!(phase(&harness), Some(CallPhase::Active));
    harness.get_by_label("Mute microphone");
    assert!(harness.query_by_label("Turn on camera").is_none());
    harness.get_by_label("Large call view").click();
    harness.run_steps(4);
    harness.get_by_label("Small call view");
    assert!(harness.query_by_label("Turn on camera").is_none());
    harness.key_press(egui::Key::Escape);
    harness.run_steps(4);
    harness.get_by_label("Hang up").click();
    harness.run_steps(4);
    assert!(harness.query_by_label("Video call").is_none());
    harness.get_by_label("Voice call").click();
    harness.run_steps(2);
    assert!(harness.state().sent.contains(&Intent::StartCall {
        protocol: ProtocolId::Telegram,
        conversation_id: "telegram:demo-ada".into(),
        video: false,
    }));
}

/// Each camera that turns on in a call leaves the bar, also after the user
/// made the call small. A change with no new camera leaves the view alone.
#[test]
fn a_camera_that_turns_on_opens_the_large_view() {
    let (_runtime, mut harness) = shell(Scenario::VoiceCall);
    let shell = harness.state_mut();
    assert_eq!(shell.call.form, Form::Bar);
    let mut call = shell.core.view().call().expect("a call").clone();
    call.kind.voice_only = false;
    for (camera, peer_camera, form) in [
        (true, false, Form::Large),
        (true, true, Form::Large),
        (true, false, Form::Bar),
        (true, true, Form::Large),
        (false, true, Form::Bar),
        (true, true, Form::Large),
    ] {
        shell.call.show(Form::Bar);
        call.update.camera = camera;
        call.update.peer_camera = peer_camera;
        shell.call.follow(Some(&call));
        assert_eq!(shell.call.form, form, "{camera} {peer_camera}");
    }
    // The bar stays when the user makes it small and nothing turns on.
    shell.call.show(Form::Bar);
    shell.call.follow(Some(&call));
    assert_eq!(shell.call.form, Form::Bar);
}

/// The settings name each device. A saved device that is not there stays
/// the choice and says so.
#[test]
fn the_settings_choose_a_device() {
    let (_runtime, mut harness) = shell(Scenario::LongChat);
    harness.state_mut().call.look.names = Some(DeviceNames {
        cameras: vec!["Desk camera".into()],
        microphones: vec!["Desk microphone".into()],
        speakers: Vec::new(),
    });
    harness.state_mut().core.dispatch(Intent::SetCallDevice {
        kind: CallDeviceKind::Speaker,
        device: Some("Old headset".into()),
    });
    open_devices(&harness.ctx);
    harness.run_steps(4);
    harness.get_by_label("Test sound");
    harness.get_by_label("Microphone level");
    harness.get_by_role_and_label(egui::accesskit::Role::ComboBox, "Speaker");
    harness
        .get_by_role_and_label(egui::accesskit::Role::ComboBox, "Camera")
        .click();
    harness.run_steps(4);
    harness.get_by_label("Desk camera").click();
    harness.run_steps(4);
    {
        let view = harness.state().core.view();
        let devices = view.call_devices();
        assert_eq!(devices.get(CallDeviceKind::Camera), Some("Desk camera"));
        assert_eq!(devices.get(CallDeviceKind::Speaker), Some("Old headset"));
    }
    harness.get_by_label("Close").click();
    harness.run_steps(4);
    assert!(!devices_open(&harness.ctx));
}

/// One quarter turn clockwise shows the left bottom corner of the picture
/// at the left top corner of the screen.
#[test]
fn a_turned_picture_keeps_its_shape() {
    assert_eq!(turned_corners(0)[0], egui::pos2(0.0, 0.0));
    assert_eq!(turned_corners(1)[0], egui::pos2(0.0, 1.0));
    assert_eq!(turned_corners(2)[0], egui::pos2(1.0, 1.0));
    assert_eq!(turned_corners(3)[0], egui::pos2(1.0, 0.0));
    let size = egui::vec2(640.0, 480.0);
    assert_eq!(turned_size(size, 1), egui::vec2(480.0, 640.0));
    assert_eq!(turned_size(size, 2), size);
    let room = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(320.0, 480.0));
    assert_eq!(fit(size, room), egui::vec2(320.0, 240.0));
}
