//! The window of a call (ADR 0019).
//!
//! A call has three forms ([`Form`]). The bar over the chats takes room of
//! the window and hides no chat ([`CallWindow::bar`]): a call that rings
//! always has it. The large view takes the whole window. The floating view
//! is a small window of its own ([`CallWindow::overlay`]), which the user
//! moves anywhere and which stays while the main window is minimized.
//!
//! The core owns the state of the call ([`thinwire_core::ActiveCall`]).
//! This module draws it, plays the ringtone, and tells the engine which
//! devices to open. The engine is part of the `video` feature. A build
//! without it offers no call, so nothing here shows.

#[cfg(feature = "video")]
pub(crate) mod engine;
mod ring;

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use eframe::egui::{self, Color32, RichText};
use thinwire_core::mutes::ChatMute;
use thinwire_core::{ActiveCall, CallDeviceKind, Intent, View, ViewNow, call_duration};
use thinwire_protocol::{CallHub, CallPhase, CallUpdate, ChatAvatar, ProtocolId};

use super::icons;
use super::theme::{self, space};

/// This build can carry the media of a WhatsApp call.
#[cfg_attr(not(feature = "whatsapp-web"), allow(dead_code))]
pub(crate) const AVAILABLE: bool = cfg!(all(feature = "whatsapp-web", feature = "video"));
/// This build can list the devices of a call, and a protocol of it calls.
pub(crate) const HAS_DEVICES: bool = cfg!(all(
    any(feature = "whatsapp-web", feature = "telegram-calls"),
    feature = "video"
));

const BAR_AVATAR: f32 = 36.0;
const STAGE_AVATAR: f32 = 120.0;
/// Side of a round button of the large view.
const ROUND: f32 = 48.0;
/// The largest width of the own picture over the other one.
const SELF_WIDTH: f32 = 176.0;
/// The floating window at its start, and its least size.
const FLOAT_SIZE: [f32; 2] = [440.0, 360.0];
const FLOAT_MIN: [f32; 2] = [340.0, 280.0];
const DIALOG_WIDTH: f32 = 380.0;
/// Behind the picture of the other person, in both themes.
const STAGE: Color32 = Color32::from_rgb(0x0B, 0x0C, 0x0F);

/// A part of the call that did not open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(feature = "video"), allow(dead_code))]
pub(crate) enum Problem {
    Camera,
    Microphone,
    Speaker,
    /// GStreamer or one of its plugins is not there.
    Unavailable,
}

impl Problem {
    const fn text(self) -> &'static str {
        match self {
            Self::Camera => {
                "The camera did not open. Another program can use it, or it needs permission."
            }
            Self::Microphone => "The microphone did not open. The other person cannot hear you.",
            Self::Speaker => "The speaker did not open. You cannot hear the other person.",
            Self::Unavailable => "A GStreamer plugin for calls is not installed.",
        }
    }
}

/// The names of the devices of this computer.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct DeviceNames {
    pub cameras: Vec<String>,
    pub microphones: Vec<String>,
    pub speakers: Vec<String>,
}

impl DeviceNames {
    pub(crate) fn of(&self, kind: CallDeviceKind) -> &[String] {
        match kind {
            CallDeviceKind::Camera => &self.cameras,
            CallDeviceKind::Microphone => &self.microphones,
            CallDeviceKind::Speaker => &self.speakers,
        }
    }
}

fn devices_id() -> egui::Id {
    egui::Id::unique("thinwire-call-devices")
}

/// Open the camera and microphone settings.
pub(crate) fn open_devices(ctx: &egui::Context) {
    ctx.data_mut(|data| data.insert_temp(devices_id(), true));
}

fn devices_open(ctx: &egui::Context) -> bool {
    ctx.data(|data| data.get_temp(devices_id()).unwrap_or(false))
}

fn close_devices(ctx: &egui::Context) {
    ctx.data_mut(|data| data.remove::<bool>(devices_id()));
}

/// Close the camera and microphone settings, as Esc does. `true` when they
/// were open.
pub(crate) fn take_escape(ctx: &egui::Context) -> bool {
    let open = devices_open(ctx);
    if open {
        close_devices(ctx);
    }
    open
}

/// How a call shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Form {
    #[default]
    Bar,
    Large,
    /// A window of its own.
    Float,
}

/// What a click in a view of the call asks for.
enum Act {
    Ask(Intent),
    Show(Form),
    Devices,
}

/// One picture of the call. The floating window draws on its own time, so
/// it gets a copy.
#[derive(Clone)]
struct Scene {
    call: ActiveCall,
    avatar: ChatAvatar,
    now: ViewNow,
    look: Look,
}

/// Between the app and the floating window.
#[derive(Default)]
struct Floating {
    scene: Option<Scene>,
    acts: Vec<Act>,
}

fn lock(floating: &Mutex<Floating>) -> MutexGuard<'_, Floating> {
    floating.lock().unwrap_or_else(PoisonError::into_inner)
}

fn float_id() -> egui::ViewportId {
    egui::ViewportId::from_hash_of("thinwire-call-float")
}

/// What the engine last gave. The window draws only this.
#[derive(Clone, Default)]
struct Look {
    remote: Option<egui::TextureHandle>,
    /// Quarter turns of the picture of the other person, clockwise.
    turns: u8,
    /// The own camera.
    preview: Option<egui::TextureHandle>,
    /// The level of the microphone, 0 to 1.
    level: f32,
    names: Option<DeviceNames>,
    problems: Vec<Problem>,
}

pub(crate) struct CallWindow {
    #[cfg_attr(not(feature = "video"), allow(dead_code))]
    hub: CallHub,
    #[cfg(feature = "video")]
    engine: Option<engine::CallEngine>,
    /// The engine has the order to list the devices.
    #[cfg(feature = "video")]
    listed: bool,
    look: Look,
    shown: Option<(ProtocolId, u64)>,
    /// The devices of this call were open one time.
    answered: bool,
    /// The camera of this side and of the other side were on.
    cameras: [bool; 2],
    form: Form,
    /// The form of a video call: the last of Large and Float that the user
    /// took.
    big: Form,
    floating: Arc<Mutex<Floating>>,
    ring: ring::Ringer,
}

impl CallWindow {
    pub(crate) fn new(hub: CallHub) -> Self {
        Self {
            hub,
            #[cfg(feature = "video")]
            engine: None,
            #[cfg(feature = "video")]
            listed: false,
            look: Look::default(),
            shown: None,
            answered: false,
            cameras: [false; 2],
            form: Form::Bar,
            big: Form::Large,
            floating: Arc::default(),
            ring: ring::Ringer::default(),
        }
    }

    /// Follow the state of the call: the size of the view, the ringtone,
    /// and the devices. The app calls it for each frame, also while the
    /// window is hidden. `open` is `false` while the app closes. It gives
    /// what the user asked for in the floating window.
    #[must_use]
    pub(crate) fn drive(
        &mut self,
        ctx: &egui::Context,
        view: &View<'_>,
        open: bool,
    ) -> Vec<Intent> {
        let call = view.call().filter(|_| open);
        self.follow(call);
        self.ring.set(call.and_then(|call| tone(call, view)));
        self.drive_devices(ctx, view, call, open && devices_open(ctx));
        self.publish(ctx, view, call);
        let mut out = Vec::new();
        let acts = std::mem::take(&mut lock(&self.floating).acts);
        self.apply(ctx, acts, &mut out);
        out
    }

    /// Give the floating window the newest state.
    fn publish(&self, ctx: &egui::Context, view: &View<'_>, call: Option<&ActiveCall>) {
        let scene = call
            .filter(|_| self.form == Form::Float)
            .map(|call| self.scene(view, call));
        if scene.is_some() {
            ctx.request_repaint_of(float_id());
        }
        lock(&self.floating).scene = scene;
    }

    fn scene(&self, view: &View<'_>, call: &ActiveCall) -> Scene {
        Scene {
            call: call.clone(),
            avatar: avatar_of(view, call),
            now: view.now(),
            look: self.look.clone(),
        }
    }

    fn apply(&mut self, ctx: &egui::Context, acts: Vec<Act>, out: &mut Vec<Intent>) {
        for act in acts {
            match act {
                Act::Ask(intent) => out.push(intent),
                Act::Show(form) => self.show(form),
                Act::Devices => {
                    open_devices(ctx);
                    // The settings show in the main window.
                    if self.form == Form::Float {
                        ctx.send_viewport_cmd_to(
                            egui::ViewportId::ROOT,
                            egui::ViewportCommand::Focus,
                        );
                    }
                }
            }
        }
    }

    fn show(&mut self, form: Form) {
        self.form = form;
        if form != Form::Bar {
            self.big = form;
        }
    }

    /// A new call starts with a new view. A video call leaves the bar when it starts here, or when the user answers it.
    pub(crate) fn follow(&mut self, call: Option<&ActiveCall>) {
        let id = call.map(|call| (call.protocol, call.update.call));
        if self.shown != id {
            self.shown = id;
            self.answered = false;
            self.cameras = [false; 2];
            self.look.remote = None;
            self.look.preview = None;
            let video = call.is_some_and(|call| call.update.outbound && call.update.video);
            self.form = if video { self.big } else { Form::Bar };
        }
        if let Some(call) = call
            && call.has_media()
            && !self.answered
        {
            self.answered = true;
            if call.update.video && self.form == Form::Bar {
                self.form = self.big;
            }
        }
        // Each camera that turns on, here or at the other side, needs a view
        // that shows it.
        let cameras = call
            .filter(|call| call.has_media())
            .map_or([false; 2], |call| {
                [call.update.camera, call.update.peer_camera]
            });
        let turned_on = cameras
            .iter()
            .zip(self.cameras)
            .any(|(now, before)| *now && !before);
        self.cameras = cameras;
        if turned_on && self.form == Form::Bar {
            self.form = self.big;
        }
    }

    #[cfg(not(feature = "video"))]
    #[allow(clippy::unused_self)]
    fn drive_devices(
        &mut self,
        _ctx: &egui::Context,
        _view: &View<'_>,
        _call: Option<&ActiveCall>,
        _settings: bool,
    ) {
    }

    /// The microphone and the camera are open only during a call that is
    /// connected or connects, and while the settings show.
    #[cfg(feature = "video")]
    fn drive_devices(
        &mut self,
        ctx: &egui::Context,
        view: &View<'_>,
        call: Option<&ActiveCall>,
        settings: bool,
    ) {
        let media = call.filter(|call| call.has_media() && !call.kind.voice_only);
        if media.is_none() && !settings {
            // The end of the engine closes every device.
            if self.engine.take().is_some() {
                self.look = Look::default();
            }
            self.listed = false;
            return;
        }
        let engine = self.engine.get_or_insert_with(|| {
            let wake = ctx.clone();
            engine::CallEngine::new(move || wake.request_repaint())
        });
        let devices = view.call_devices().clone();
        let want = match media {
            Some(call) => engine::Want {
                target: Some(engine::CallTarget {
                    call: call.update.call,
                    bus: self.hub.bus(call.protocol),
                    raw: call.kind.helper_sound,
                }),
                camera: call.update.camera,
                // The helper of a Telegram call has the sound devices (ADR
                // 0020). The settings still show the meter.
                microphone: !call.kind.helper_sound || settings,
                devices,
            },
            None => engine::Want {
                target: None,
                camera: true,
                microphone: true,
                devices,
            },
        };
        engine.set_muted(media.is_some_and(|call| call.update.muted));
        let camera = want.camera;
        engine.set(want);
        if settings && !self.listed {
            engine.list_devices();
        }
        self.listed = settings;
        if let Some(frame) = engine.take_remote() {
            upload(ctx, &mut self.look.remote, "thinwire-call-remote", &frame);
        }
        if let Some(frame) = engine.take_preview() {
            upload(ctx, &mut self.look.preview, "thinwire-call-self", &frame);
        }
        if !camera {
            self.look.preview = None;
        }
        self.look.turns = engine.turns();
        self.look.level = engine.level();
        self.look.names = engine.devices();
        self.look.problems = engine.problems();
    }

    /// Invented pictures and devices for a snapshot.
    #[cfg(all(test, feature = "ui-snapshots"))]
    pub(crate) fn show_demo(&mut self, ctx: &egui::Context) {
        if self.look.remote.is_some() {
            return;
        }
        let picture = |name: &str, low: [u8; 3], high: [u8; 3]| {
            let (width, height) = (160_usize, 120_usize);
            let pixels = (0..width * height)
                .map(|index| {
                    let part = (index / width) as f32 / height as f32;
                    let mix = |at: usize| {
                        (f32::from(low[at]) * (1.0 - part) + f32::from(high[at]) * part) as u8
                    };
                    Color32::from_rgb(mix(0), mix(1), mix(2))
                })
                .collect();
            let image = egui::ColorImage::new([width, height], pixels);
            Some(ctx.load_texture(name, image, egui::TextureOptions::LINEAR))
        };
        self.look = Look {
            remote: picture("demo-remote", [0x7A, 0x9C, 0xC6], [0xE8, 0xC5, 0x9A]),
            turns: 0,
            preview: picture("demo-self", [0x4F, 0x7A, 0x6B], [0xC9, 0xD8, 0xB0]),
            level: 0.4,
            names: Some(DeviceNames::default()),
            problems: Vec::new(),
        };
    }

    #[cfg(all(test, feature = "ui-snapshots"))]
    pub(crate) fn float_demo(&mut self) {
        self.show(Form::Float);
    }

    /// Close every device and stop the ringtone.
    pub(crate) fn shutdown(&mut self) {
        self.ring.set(None);
        #[cfg(feature = "video")]
        {
            self.engine = None;
        }
    }

    /// The call as a bar over the chats. Call it before the chats draw: the
    /// bar takes its height from them.
    pub(crate) fn bar(&mut self, ui: &mut egui::Ui, view: &View<'_>, out: &mut Vec<Intent>) {
        let Some(call) = view.call() else {
            return;
        };
        let ringing = call.update.phase == CallPhase::Ringing;
        if self.form == Form::Large && !ringing {
            // Esc makes the call small. It does not reach the chat behind.
            if !devices_open(ui.ctx())
                && ui.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
            {
                self.show(Form::Bar);
            } else {
                return;
            }
        }
        let problem = self.look.problems.first().copied();
        let palette = theme::palette(ui);
        egui::Panel::top("thinwire-call-bar")
            .resizable(false)
            .show_separator_line(true)
            .frame(
                egui::Frame::new()
                    .fill(palette.surface)
                    .inner_margin(egui::Margin::symmetric(space::L as i8, space::S as i8)),
            )
            .show(ui, |ui| {
                // The left side holds `out` for the picture of the chat.
                let mut asked = Vec::new();
                egui::Sides::new().shrink_left().truncate().show(
                    ui,
                    |ui| {
                        let avatar = avatar_of(view, call);
                        paint_peer(ui, call, &avatar, BAR_AVATAR, palette.surface, out);
                        ui.add_space(space::XS);
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 0.0;
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&call.update.title)
                                        .text_style(theme::row_title())
                                        .color(palette.text),
                                )
                                .truncate(),
                            );
                            state_label(ui, call, view.now(), palette.text2);
                            if let Some(problem) = problem
                                && call.has_media()
                            {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(problem.text()).small().color(palette.error),
                                    )
                                    .truncate(),
                                );
                            }
                        });
                    },
                    |ui| {
                        if ringing {
                            ring_buttons(ui, &call.update, &mut asked);
                        } else {
                            self.bar_buttons(ui, call, &mut asked);
                        }
                    },
                );
                if call.update.video_asked && !call.update.camera {
                    video_question(ui, &call.update, &mut asked);
                }
                out.append(&mut asked);
            });
    }

    /// From right to left.
    fn bar_buttons(&mut self, ui: &mut egui::Ui, call: &ActiveCall, out: &mut Vec<Intent>) {
        let palette = theme::palette(ui);
        if filled(ui, "Hang up", palette.error, palette.on_accent).clicked() {
            out.push(Intent::EndCall);
        }
        if super::ui::icon_button(ui, "Large call view", icons::enlarge, palette.text2)
            .on_hover_text("Show the call in the whole window")
            .clicked()
        {
            self.show(Form::Large);
        }
        let (name, hint, form) = if self.form == Form::Float {
            ("Close call window", "Show the call only here", Form::Bar)
        } else {
            (
                "Float call",
                "Show the call in a window of its own",
                Form::Float,
            )
        };
        if super::ui::icon_button(ui, name, icons::float, palette.text2)
            .on_hover_text(hint)
            .clicked()
        {
            self.show(form);
        }
        let update = &call.update;
        // A voice-only account never sends a picture (ADR 0020).
        if !call.kind.voice_only {
            ui.add_enabled_ui(update.phase == CallPhase::Active, |ui| {
                let (name, icon) = camera_face(update);
                if super::ui::icon_button(ui, name, icon, palette.text2)
                    .on_hover_text(name)
                    .clicked()
                {
                    out.push(Intent::SetCallCamera(!update.camera));
                }
            });
        }
        ui.add_enabled_ui(call.has_media(), |ui| {
            let (name, icon) = microphone_face(update);
            if super::ui::icon_button(ui, name, icon, palette.text2)
                .on_hover_text(name)
                .clicked()
            {
                out.push(Intent::SetCallMuted(!update.muted));
            }
        });
    }

    /// The large or the floating view, and the camera and microphone
    /// settings. Call it after the chats draw.
    pub(crate) fn overlay(&mut self, ctx: &egui::Context, view: &View<'_>, out: &mut Vec<Intent>) {
        // `shown` is empty while the app closes: no window stays.
        if let Some(call) = view.call().filter(|_| self.shown.is_some())
            && call.update.phase != CallPhase::Ringing
        {
            match self.form {
                Form::Bar => {}
                Form::Large => {
                    let scene = self.scene(view, call);
                    let mut acts = Vec::new();
                    egui::Modal::new(egui::Id::unique("thinwire-call-stage"))
                        .frame(egui::Frame::new().fill(STAGE))
                        .show(ctx, |ui| {
                            let size = ctx.content_rect().size();
                            stage(ui, &scene, Form::Large, size, &mut acts);
                        });
                    self.apply(ctx, acts, out);
                }
                Form::Float => self.float(ctx, view, call),
            }
        }
        if devices_open(ctx) {
            self.devices_dialog(ctx, view, out);
        }
    }

    /// The floating window. Its clicks go to the next [`Self::drive`].
    fn float(&self, ctx: &egui::Context, view: &View<'_>, call: &ActiveCall) {
        self.publish(ctx, view, Some(call));
        let floating = Arc::clone(&self.floating);
        // Wayland has no call for "on top": there the user pins the window
        // in the menu of the window manager.
        let window = egui::ViewportBuilder::default()
            .with_title("Thinwire call")
            .with_app_id(thinwire_notify::APP_ID)
            .with_inner_size(FLOAT_SIZE)
            .with_min_inner_size(FLOAT_MIN)
            .with_always_on_top();
        ctx.show_viewport_deferred(float_id(), window, move |ui, class| {
            let Some(scene) = lock(&floating).scene.clone() else {
                return;
            };
            let mut acts = Vec::new();
            if class == egui::ViewportClass::EmbeddedWindow {
                stage(ui, &scene, Form::Float, FLOAT_SIZE.into(), &mut acts);
            } else {
                // A close of this window does not end the call.
                if ui.input(|input| input.viewport().close_requested()) {
                    acts.push(Act::Show(Form::Bar));
                }
                egui::CentralPanel::default()
                    .frame(egui::Frame::new().fill(STAGE))
                    .show(ui, |ui| {
                        let size = ui.available_size();
                        stage(ui, &scene, Form::Float, size, &mut acts);
                    });
            }
            if !acts.is_empty() {
                lock(&floating).acts.append(&mut acts);
                ui.ctx().request_repaint_of(egui::ViewportId::ROOT);
            }
        });
    }

    fn devices_dialog(&self, ctx: &egui::Context, view: &View<'_>, out: &mut Vec<Intent>) {
        let in_call = view.call().filter(|call| call.has_media());
        let mut done = false;
        // The box is higher than a small window. It scrolls there, and
        // Close stays in view.
        let foot = space::M + theme::MIN_TARGET;
        let room = ctx.content_rect().height() - 2.0 * (space::XL + space::L) - foot;
        let modal = theme::dialog(ctx, devices_id().with("modal")).show(ctx, |ui| {
            let palette = theme::palette(ui);
            ui.set_width(DIALOG_WIDTH);
            let scroll = egui::ScrollArea::vertical()
                .max_height(room)
                .min_scrolled_height(room);
            scroll.show(ui, |ui| {
            ui.label(
                RichText::new("Camera and microphone")
                    .heading()
                    .color(palette.text),
            );
            let hint = if in_call.is_some() {
                "A change here applies to this call at once."
            } else {
                "The camera and the microphone are on while this box is open. Nothing is sent or saved."
            };
            ui.label(
                RichText::new(hint)
                    .text_style(theme::secondary())
                    .color(palette.text2),
            );
            ui.add_space(space::M);

            self.picker(ui, view, CallDeviceKind::Camera, out);
            ui.add_space(space::XS);
            self.camera_box(ui, in_call.is_some_and(|call| !call.update.camera));
            ui.add_space(space::M);

            self.picker(ui, view, CallDeviceKind::Microphone, out);
            ui.add_space(space::XS);
            meter(ui, self.look.level);
            ui.add_space(space::M);

            self.picker(ui, view, CallDeviceKind::Speaker, out);
            ui.add_space(space::XS);
            if ui.button("Test sound").clicked() {
                self.test_sound(view);
            }
            for problem in &self.look.problems {
                // The preview box says it for the camera.
                if *problem != Problem::Camera {
                    ui.label(RichText::new(problem.text()).color(palette.error));
                }
            }
            });
            ui.add_space(space::M);
            if ui.button("Close").clicked() {
                done = true;
            }
        });
        if done || modal.should_close() {
            close_devices(ctx);
        }
    }

    /// The choice of one device: the default of the OS, or one by name.
    fn picker(
        &self,
        ui: &mut egui::Ui,
        view: &View<'_>,
        kind: CallDeviceKind,
        out: &mut Vec<Intent>,
    ) {
        let label = kind_label(kind);
        let palette = theme::palette(ui);
        ui.label(
            RichText::new(label)
                .small()
                .family(theme::semibold())
                .color(palette.text3),
        );
        let devices = view.call_devices();
        let current = devices.get(kind);
        let names = self.look.names.as_ref().map(|names| names.of(kind));
        let gone = current.is_some_and(|name| {
            names.is_some_and(|names| !names.iter().any(|known| known == name))
        });
        let shown = match current {
            None => DEFAULT_DEVICE.to_owned(),
            Some(name) if gone => format!("{name} (not connected)"),
            Some(name) => name.to_owned(),
        };
        let choice = egui::ComboBox::from_id_salt(("thinwire-call-device", label))
            .width(ui.available_width())
            .truncate()
            .selected_text(shown)
            .show_ui(ui, |ui| {
                if ui
                    .selectable_label(current.is_none(), DEFAULT_DEVICE)
                    .clicked()
                {
                    out.push(Intent::SetCallDevice { kind, device: None });
                }
                for name in names.unwrap_or_default() {
                    if ui
                        .selectable_label(current == Some(name.as_str()), name)
                        .clicked()
                    {
                        out.push(Intent::SetCallDevice {
                            kind,
                            device: Some(name.clone()),
                        });
                    }
                }
            });
        super::a11y::name(ui.ctx(), choice.response.id, label);
    }

    /// The picture of the camera, or why there is none.
    fn camera_box(&self, ui: &mut egui::Ui, off: bool) {
        let width = ui.available_width();
        let (rect, _) =
            ui.allocate_exact_size(egui::vec2(width, width * 9.0 / 16.0), egui::Sense::hover());
        let corner = egui::CornerRadius::same(theme::radius::CONTROL);
        ui.painter().rect_filled(rect, corner, STAGE);
        if let Some(preview) = &self.look.preview {
            let size = fit(preview.resolution_vec2(), rect);
            mirrored(preview).paint_at(ui, egui::Rect::from_center_size(rect.center(), size));
            return;
        }
        let text = if off {
            "The camera is off in this call."
        } else if self.look.problems.contains(&Problem::Unavailable) {
            Problem::Unavailable.text()
        } else if self.look.problems.contains(&Problem::Camera) {
            Problem::Camera.text()
        } else {
            "The camera starts\u{2026}"
        };
        let ink = theme::Palette::DARK.text2;
        ui.put(
            rect.shrink(space::L),
            egui::Label::new(RichText::new(text).color(ink)).wrap(),
        );
    }

    #[cfg(feature = "video")]
    fn test_sound(&self, view: &View<'_>) {
        if let Some(engine) = &self.engine {
            engine.test_sound(view.call_devices().speaker.clone());
        }
    }

    #[cfg(not(feature = "video"))]
    #[allow(clippy::unused_self)]
    fn test_sound(&self, _view: &View<'_>) {}
}

const DEFAULT_DEVICE: &str = "System default";

/// The picture of the call with its controls, in the large and the floating
/// view.
fn stage(ui: &mut egui::Ui, scene: &Scene, form: Form, size: egui::Vec2, acts: &mut Vec<Act>) {
    // Light text on the dark stage, also in the light theme.
    *ui.visuals_mut() = theme::visuals(&theme::Palette::DARK, egui::Theme::Dark);
    let palette = theme::palette(ui);
    let look = &scene.look;
    let update = &scene.call.update;
    let (screen, _) = ui.allocate_exact_size(size, egui::Sense::hover());
    ui.painter().rect_filled(screen, 0.0, STAGE);
    let picture = look.remote.as_ref().filter(|_| update.peer_camera);
    if let Some(remote) = picture {
        let size = turned_size(remote.resolution_vec2(), look.turns);
        let rect = egui::Rect::from_center_size(screen.center(), fit(size, screen));
        paint_turned(ui, remote, rect, look.turns);
    }
    let side = STAGE_AVATAR.min(screen.height() * 0.28);
    let mut top = screen.shrink(if form == Form::Float {
        space::S
    } else {
        space::L
    });
    if picture.is_some() {
        // The name reads on each picture.
        let band = egui::vec2(screen.width(), top.min.y - screen.min.y + 48.0);
        ui.painter().rect_filled(
            egui::Rect::from_min_size(screen.min, band),
            0.0,
            Color32::from_black_alpha(150),
        );
    } else {
        top.min.y = screen.center().y - side;
    }
    ui.scope_builder(egui::UiBuilder::new().max_rect(top), |ui| {
        ui.vertical_centered(|ui| {
            ui.spacing_mut().item_spacing.y = space::XS;
            if picture.is_none() {
                let mut out = Vec::new();
                paint_peer(ui, &scene.call, &scene.avatar, side, STAGE, &mut out);
                acts.extend(out.into_iter().map(Act::Ask));
            }
            ui.add(
                egui::Label::new(RichText::new(&update.title).heading().color(palette.text))
                    .truncate(),
            );
            state_label(ui, &scene.call, scene.now, palette.text2);
            for problem in &look.problems {
                ui.label(RichText::new(problem.text()).small().color(palette.error));
            }
            if update.video_asked && !update.camera {
                ui.label(RichText::new(video_text(update)).color(palette.text));
                if filled(ui, "Turn on camera", palette.accent, palette.on_accent).clicked() {
                    acts.push(Act::Ask(Intent::SetCallCamera(true)));
                }
            }
        });
    });
    if let Some(preview) = look.preview.as_ref().filter(|_| update.camera) {
        paint_self(ui, preview, screen);
    }
    stage_buttons(ui, scene, form, screen, acts);
}

fn stage_buttons(
    ui: &mut egui::Ui,
    scene: &Scene,
    form: Form,
    screen: egui::Rect,
    acts: &mut Vec<Act>,
) {
    let palette = theme::palette(ui);
    let update = &scene.call.update;
    let gap = space::S;
    let camera = !scene.call.kind.voice_only;
    let count = if form == Form::Float { 4.0 } else { 5.0 } + if camera { 1.0 } else { 0.0 };
    let width = ROUND * count + gap * (count - 1.0);
    let row = egui::Rect::from_min_size(
        egui::pos2(
            screen.center().x - width / 2.0,
            screen.bottom() - ROUND - space::L,
        ),
        egui::vec2(width, ROUND),
    );
    let layout = egui::Layout::left_to_right(egui::Align::Center);
    let place = egui::UiBuilder::new().max_rect(row).layout(layout);
    ui.scope_builder(place, |ui| {
        ui.spacing_mut().item_spacing.x = gap;
        let plain = (palette.surface, palette.text);
        // A device that is off has the inverse colors.
        let off = (palette.text, palette.bg);
        let (name, icon) = microphone_face(update);
        let colors = if update.muted { off } else { plain };
        if round(ui, name, icon, colors, scene.call.has_media()).clicked() {
            acts.push(Act::Ask(Intent::SetCallMuted(!update.muted)));
        }
        if camera {
            let (name, icon) = camera_face(update);
            let colors = if update.camera { plain } else { off };
            let active = update.phase == CallPhase::Active;
            if round(ui, name, icon, colors, active).clicked() {
                acts.push(Act::Ask(Intent::SetCallCamera(!update.camera)));
            }
        }
        if round(ui, "Camera and microphone", icons::gear, plain, true).clicked() {
            acts.push(Act::Devices);
        }
        if form == Form::Float {
            if round(ui, "Large call view", icons::enlarge, plain, true).clicked() {
                acts.push(Act::Show(Form::Large));
            }
        } else {
            if round(ui, "Float call", icons::float, plain, true).clicked() {
                acts.push(Act::Show(Form::Float));
            }
            if round(ui, "Small call view", icons::shrink, plain, true).clicked() {
                acts.push(Act::Show(Form::Bar));
            }
        }
        let red = (palette.error, palette.on_accent);
        if round(ui, "Hang up", icons::hang_up, red, true).clicked() {
            acts.push(Act::Ask(Intent::EndCall));
        }
    });
}

const fn kind_label(kind: CallDeviceKind) -> &'static str {
    match kind {
        CallDeviceKind::Camera => "Camera",
        CallDeviceKind::Microphone => "Microphone",
        CallDeviceKind::Speaker => "Speaker",
    }
}

/// The tone of a call that waits. A muted chat does not ring, and nothing
/// rings with the notifications off.
fn tone(call: &ActiveCall, view: &View<'_>) -> Option<ring::Tone> {
    match call.update.phase {
        CallPhase::Ringing => {
            let muted = view.chat_mute(call.protocol, &call.update.conversation_id);
            (view.notifications() && muted == ChatMute::None).then_some(ring::Tone::Incoming)
        }
        CallPhase::Calling => Some(ring::Tone::Outgoing),
        _ => None,
    }
}

/// The state of the call in words.
fn state_line(call: &ActiveCall, now: ViewNow) -> String {
    let update = &call.update;
    let line = match update.phase {
        CallPhase::Ringing if update.video => "Incoming video call".to_owned(),
        CallPhase::Ringing => "Incoming voice call".to_owned(),
        CallPhase::Calling if update.rings => "Ringing\u{2026}".to_owned(),
        CallPhase::Calling => "Calling\u{2026}".to_owned(),
        CallPhase::Connecting => "Connecting\u{2026}".to_owned(),
        CallPhase::Active => {
            let now = match now {
                ViewNow::Local(now) => now.timestamp(),
                ViewNow::Fixed(now) => now.timestamp(),
            };
            call_duration(call.since.map_or(0, |since| now - since))
        }
        CallPhase::Ended(_) => "Call ended".to_owned(),
    };
    if update.phase == CallPhase::Active && update.peer_muted {
        format!("{line} \u{b7} Their microphone is off")
    } else {
        line
    }
}

fn state_label(ui: &mut egui::Ui, call: &ActiveCall, now: ViewNow, ink: Color32) {
    let label = ui.add(
        egui::Label::new(
            RichText::new(state_line(call, now))
                .text_style(theme::secondary())
                .color(ink),
        )
        .truncate(),
    );
    // A screen reader says each new state, not each second.
    if call.update.phase != CallPhase::Active {
        super::a11y::live(ui.ctx(), label.id);
    }
}

fn video_text(update: &CallUpdate) -> String {
    format!("{} asks to change to a video call.", update.title)
}

fn video_question(ui: &mut egui::Ui, update: &CallUpdate, out: &mut Vec<Intent>) {
    let palette = theme::palette(ui);
    ui.add_space(space::XS);
    ui.horizontal(|ui| {
        ui.label(RichText::new(video_text(update)).color(palette.text));
        if filled(ui, "Turn on camera", palette.accent, palette.on_accent).clicked() {
            out.push(Intent::SetCallCamera(true));
        }
    });
}

/// From right to left.
fn ring_buttons(ui: &mut egui::Ui, update: &CallUpdate, out: &mut Vec<Intent>) {
    let palette = theme::palette(ui);
    if update.video && filled(ui, "Answer with video", palette.ok, palette.on_accent).clicked() {
        out.push(Intent::AnswerCall { video: true });
    }
    let voice = if update.video {
        filled(ui, "Answer, camera off", palette.bg, palette.text)
    } else {
        filled(ui, "Answer", palette.ok, palette.on_accent)
    };
    if voice.clicked() {
        out.push(Intent::AnswerCall { video: false });
    }
    if filled(ui, "Decline", palette.error, palette.on_accent).clicked() {
        out.push(Intent::EndCall);
    }
}

fn microphone_face(update: &CallUpdate) -> (&'static str, super::ui::Icon) {
    if update.muted {
        ("Unmute microphone", icons::microphone_off)
    } else {
        ("Mute microphone", icons::microphone)
    }
}

fn camera_face(update: &CallUpdate) -> (&'static str, super::ui::Icon) {
    if update.camera {
        ("Turn off camera", icons::camera)
    } else {
        ("Turn on camera", icons::camera_off)
    }
}

fn filled(ui: &mut egui::Ui, text: &str, fill: Color32, ink: Color32) -> egui::Response {
    ui.add(egui::Button::new(RichText::new(text).color(ink)).fill(fill))
}

fn round(
    ui: &mut egui::Ui,
    name: &str,
    icon: super::ui::Icon,
    (fill, ink): (Color32, Color32),
    enabled: bool,
) -> egui::Response {
    let button = egui::Button::new("")
        .fill(fill)
        .corner_radius(egui::CornerRadius::same(theme::radius::PILL))
        .min_size(egui::vec2(ROUND, ROUND));
    let response = ui.add_enabled(enabled, button);
    let ink = if enabled {
        ink
    } else {
        ink.gamma_multiply(0.5)
    };
    icon(ui.painter(), response.rect.center(), 22.0, ink);
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, name));
    response.on_hover_text(name)
}

/// The picture of the chat of the call.
fn avatar_of(view: &View<'_>, call: &ActiveCall) -> ChatAvatar {
    view.conversation(call.protocol, &call.update.conversation_id)
        .map(|row| row.avatar.clone())
        .unwrap_or_default()
}

fn paint_peer(
    ui: &mut egui::Ui,
    call: &ActiveCall,
    avatar: &ChatAvatar,
    side: f32,
    ring: Color32,
    out: &mut Vec<Intent>,
) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(side, side), egui::Sense::hover());
    super::photos::paint_avatar(
        ui,
        rect,
        call.protocol,
        &call.update.conversation_id,
        &call.update.title,
        avatar,
        ring,
        out,
    );
}

/// The own picture, in the corner of the view.
fn paint_self(ui: &egui::Ui, preview: &egui::TextureHandle, screen: egui::Rect) {
    let source = preview.resolution_vec2();
    let width = SELF_WIDTH.min(screen.width() * 0.28);
    let size = egui::vec2(width, width * source.y / source.x.max(1.0));
    // Over the row of buttons, so a small window hides no button.
    let corner = screen.right_bottom() - egui::vec2(space::L, ROUND + space::XL);
    let rect = egui::Rect::from_min_max(corner - size, corner);
    mirrored(preview).paint_at(ui, rect);
}

/// The own picture as a mirror shows it.
fn mirrored(preview: &egui::TextureHandle) -> egui::Image<'_> {
    egui::Image::new(preview)
        .uv(egui::Rect::from_min_max(
            egui::pos2(1.0, 0.0),
            egui::pos2(0.0, 1.0),
        ))
        .corner_radius(egui::CornerRadius::same(theme::radius::CONTROL))
}

/// The level of the microphone.
fn meter(ui: &mut egui::Ui, level: f32) {
    let palette = theme::palette(ui);
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), space::S),
        egui::Sense::hover(),
    );
    let corner = egui::CornerRadius::same(theme::radius::PILL);
    ui.painter().rect_filled(rect, corner, palette.surface);
    let mut full = rect;
    full.set_width(rect.width() * level.clamp(0.0, 1.0));
    ui.painter().rect_filled(full, corner, palette.ok);
    response.widget_info(|| {
        egui::WidgetInfo::labeled(egui::Role::ProgressIndicator, true, "Microphone level")
    });
}

/// The largest size with the shape of `size` that fits in `room`.
fn fit(size: egui::Vec2, room: egui::Rect) -> egui::Vec2 {
    let scale = (room.width() / size.x.max(1.0)).min(room.height() / size.y.max(1.0));
    size * scale.max(0.0)
}

fn turned_size(size: egui::Vec2, turns: u8) -> egui::Vec2 {
    if turns % 2 == 1 {
        egui::vec2(size.y, size.x)
    } else {
        size
    }
}

/// The corner of the picture that each corner of the screen shows, from the
/// left top corner clockwise, after `turns` quarter turns clockwise.
fn turned_corners(turns: u8) -> [egui::Pos2; 4] {
    const CORNERS: [egui::Pos2; 4] = [
        egui::pos2(0.0, 0.0),
        egui::pos2(1.0, 0.0),
        egui::pos2(1.0, 1.0),
        egui::pos2(0.0, 1.0),
    ];
    let back = 4 - usize::from(turns % 4);
    std::array::from_fn(|corner| CORNERS[(corner + back) % 4])
}

fn paint_turned(ui: &egui::Ui, picture: &egui::TextureHandle, rect: egui::Rect, turns: u8) {
    let mut mesh = egui::Mesh::with_texture(picture.id());
    let places = [
        rect.left_top(),
        rect.right_top(),
        rect.right_bottom(),
        rect.left_bottom(),
    ];
    for (pos, uv) in places.into_iter().zip(turned_corners(turns)) {
        mesh.vertices.push(egui::epaint::Vertex {
            pos,
            uv,
            color: Color32::WHITE,
        });
    }
    mesh.add_triangle(0, 1, 2);
    mesh.add_triangle(0, 2, 3);
    ui.painter().add(mesh);
}

#[cfg(feature = "video")]
fn upload(
    ctx: &egui::Context,
    texture: &mut Option<egui::TextureHandle>,
    name: &str,
    frame: &super::video::player::Frame,
) {
    let image = egui::ColorImage::from_rgba_unmultiplied(
        [frame.width as usize, frame.height as usize],
        &frame.rgba,
    );
    match texture {
        Some(texture) => texture.set(image, egui::TextureOptions::LINEAR),
        None => *texture = Some(ctx.load_texture(name, image, egui::TextureOptions::LINEAR)),
    }
}

#[cfg(test)]
mod tests;
