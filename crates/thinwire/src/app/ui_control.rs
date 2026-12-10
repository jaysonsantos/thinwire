//! Window control (ADR 0017): the command line and the MCP server read the
//! widgets of the window, click, type, press keys, and scroll.
//!
//! An egui plugin does the work between frames. Its output hook keeps the
//! widgets of the newest AccessKit tree, and its input hook adds the events
//! of a request to the input of the next frame. So a request acts as the
//! user does, through the same widgets and the same intents.
//!
//! A request finds its widget in the tree of the frame before. A widget
//! that is not there gets [`ErrorCode::NotFound`], not a click on nothing.
//! The reply goes after the frame that took the last event. A request that
//! gets no frame in [`super::control::FRAME_LIMIT`] ends with the error of
//! a picture request.
//!
//! No log line and no `Debug` has a widget name or a typed text.

use std::collections::VecDeque;

use eframe::egui::{self, accesskit};
use thinwire_core::control::{Command, ErrorCode, Reply, Target, WidgetInfo};

use super::control::{Slot, take};

/// One widget of the newest tree. The place is in points.
#[derive(Clone)]
struct Widget {
    id: u64,
    role: accesskit::Role,
    name: String,
    value: Option<String>,
    rect: egui::Rect,
    focused: bool,
    disabled: bool,
    click: bool,
    focus: bool,
    set_value: bool,
}

impl Widget {
    fn info(&self) -> WidgetInfo {
        let mut actions = Vec::new();
        if self.click {
            actions.push("click".to_owned());
        }
        if self.focus {
            actions.push("focus".to_owned());
        }
        if self.set_value {
            actions.push("set_value".to_owned());
        }
        WidgetInfo {
            id: self.id,
            role: format!("{:?}", self.role),
            name: self.name.clone(),
            value: self.value.clone(),
            x: self.rect.min.x,
            y: self.rect.min.y,
            width: self.rect.width(),
            height: self.rect.height(),
            focused: self.focused,
            disabled: self.disabled,
            actions,
        }
    }
}

/// The input of one frame.
struct Step {
    events: Vec<egui::Event>,
}

impl Step {
    const fn of(events: Vec<egui::Event>) -> Self {
        Self { events }
    }
}

/// One request that waits for a frame.
enum Job {
    Tree(Slot),
    Act { command: Command, slot: Slot },
}

/// A request whose events go into the next frames, one step each frame.
struct Running {
    steps: VecDeque<Step>,
    slot: Slot,
}

/// The plugin. The app adds it with the first window request.
#[derive(Default)]
pub(crate) struct UiControl {
    /// The widgets of the newest tree, in reading order. `None` before the
    /// first tree.
    widgets: Option<Vec<Widget>>,
    jobs: VecDeque<Job>,
    running: Option<Running>,
    /// Requests for the tree of the frame that runs now.
    trees: Vec<Slot>,
    /// Requests whose last step went into the frame that runs now.
    finished: Vec<Slot>,
}

impl UiControl {
    fn busy(&self) -> bool {
        !self.jobs.is_empty()
            || self.running.is_some()
            || !self.trees.is_empty()
            || !self.finished.is_empty()
    }

    /// Start the next request, if no request runs. A tree request only
    /// waits for the output of this frame. An action needs a tree.
    fn start(&mut self, screen: egui::Rect) {
        while self.running.is_none() {
            let Some(widgets) = self.widgets.as_ref() else {
                return;
            };
            let Some(job) = self.jobs.pop_front() else {
                return;
            };
            match job {
                Job::Tree(slot) => self.trees.push(slot),
                Job::Act { command, slot } => {
                    // The time limit already answered it.
                    if slot.lock().map(|replier| replier.is_none()).unwrap_or(true) {
                        continue;
                    }
                    match steps(widgets, &command, screen) {
                        Ok(steps) => {
                            self.running = Some(Running {
                                steps: steps.into(),
                                slot,
                            });
                        }
                        Err(reply) => {
                            if let Some(replier) = take(&slot) {
                                replier.send(reply);
                            }
                        }
                    }
                }
            }
        }
    }
}

impl egui::Plugin for UiControl {
    fn debug_name(&self) -> &'static str {
        "thinwire_ui_control"
    }

    fn input_hook(&mut self, ctx: &egui::Context, input: &mut egui::RawInput) {
        let screen = input.screen_rect.unwrap_or_else(|| ctx.content_rect());
        self.start(screen);
        if let Some(running) = self.running.as_mut() {
            if let Some(step) = running.steps.pop_front() {
                input.events.extend(step.events);
            }
            if running.steps.is_empty()
                && let Some(running) = self.running.take()
            {
                self.finished.push(running.slot);
            }
        }
    }

    fn output_hook(&mut self, ctx: &egui::Context, output: &mut egui::FullOutput) {
        if let Some(update) = output.platform_output.accesskit_update.as_ref() {
            self.widgets = Some(widgets(update));
        }
        if let Some(widgets) = self.widgets.as_ref() {
            let infos: Vec<WidgetInfo> = widgets.iter().map(Widget::info).collect();
            for slot in self.trees.drain(..) {
                if let Some(replier) = take(&slot) {
                    replier.send(Reply::UiTree {
                        widgets: infos.clone(),
                    });
                }
            }
        }
        for slot in self.finished.drain(..) {
            if let Some(replier) = take(&slot) {
                replier.send(Reply::Done);
            }
        }
        if self.busy() {
            ctx.request_repaint();
        }
    }
}

/// Queue one window request. The tree comes from AccessKit, so this turns
/// AccessKit on. It never turns it off: eframe owns that for a screen
/// reader.
pub(crate) fn queue(ctx: &egui::Context, command: Command, slot: Slot) {
    ctx.enable_accesskit();
    ctx.add_plugin(UiControl::default());
    let job = if command == Command::UiTree {
        Job::Tree(slot)
    } else {
        Job::Act { command, slot }
    };
    ctx.with_plugin::<UiControl, _>(|plugin| plugin.jobs.push_back(job));
    ctx.request_repaint();
}

/// The widgets of a tree that have a name or take an action, in reading
/// order: top to bottom, then left to right.
fn widgets(update: &accesskit::TreeUpdate) -> Vec<Widget> {
    let mut list: Vec<Widget> = update
        .nodes
        .iter()
        .filter_map(|(id, node)| {
            let bounds = node.bounds()?;
            // egui puts the text of a label in its value, not its name.
            let name = node
                .label()
                .or_else(|| (node.role() == accesskit::Role::Label).then(|| node.value())?)
                .unwrap_or_default()
                .to_owned();
            let click = node.supports_action(accesskit::Action::Click);
            let focus = node.supports_action(accesskit::Action::Focus);
            let set_value = node.supports_action(accesskit::Action::SetValue);
            if name.is_empty() && !click && !set_value {
                return None;
            }
            // A label has its text in both: show it one time.
            let value = node
                .value()
                .filter(|value| *value != name)
                .map(str::to_owned);
            #[expect(
                clippy::cast_possible_truncation,
                reason = "egui makes the bounds from f32 points"
            )]
            let rect = egui::Rect::from_min_max(
                egui::pos2(bounds.x0 as f32, bounds.y0 as f32),
                egui::pos2(bounds.x1 as f32, bounds.y1 as f32),
            );
            Some(Widget {
                id: id.0,
                role: node.role(),
                name,
                value,
                rect,
                focused: *id == update.focus,
                disabled: node.is_disabled(),
                click,
                focus,
                set_value,
            })
        })
        .collect();
    list.sort_by(|a, b| {
        a.rect
            .min
            .y
            .total_cmp(&b.rect.min.y)
            .then(a.rect.min.x.total_cmp(&b.rect.min.x))
            .then(a.id.cmp(&b.id))
    });
    list
}

fn not_found() -> Reply {
    Reply::error(
        ErrorCode::NotFound,
        "No widget has this id or name now. The ui_tree command lists the widgets.",
    )
}

fn bad(message: &str) -> Reply {
    Reply::error(ErrorCode::BadRequest, message)
}

/// The widget of `target`, or `None` for a request with no target.
fn find<'a>(widgets: &'a [Widget], target: &Target) -> Result<Option<&'a Widget>, Reply> {
    if let Some(id) = target.id {
        return widgets
            .iter()
            .find(|widget| widget.id == id)
            .map(Some)
            .ok_or_else(not_found);
    }
    let Some(name) = target.name.as_deref() else {
        return Ok(None);
    };
    widgets
        .iter()
        .filter(|widget| widget.name == name)
        .nth(target.index.unwrap_or(0) as usize)
        .map(Some)
        .ok_or_else(not_found)
}

fn action(widget: &Widget, action: accesskit::Action) -> egui::Event {
    egui::Event::AccessKitActionRequest(accesskit::ActionRequest {
        action,
        target_tree: accesskit::TreeId::ROOT,
        target_node: accesskit::NodeId(widget.id),
        data: None,
    })
}

fn press(pos: egui::Pos2, button: egui::PointerButton, pressed: bool) -> egui::Event {
    egui::Event::PointerButton {
        pos,
        button,
        pressed,
        modifiers: egui::Modifiers::NONE,
    }
}

/// The input of `command`, one step for each frame.
fn steps(widgets: &[Widget], command: &Command, screen: egui::Rect) -> Result<Vec<Step>, Reply> {
    match command {
        Command::UiClick { target, button } => {
            let Some(widget) = find(widgets, target)? else {
                return Err(bad("ui_click needs a widget id or name."));
            };
            let pos = widget.rect.center();
            let pointer = |clicks: usize, button: egui::PointerButton| {
                let mut events = Vec::new();
                for _ in 0..clicks {
                    events.push(press(pos, button, true));
                    events.push(press(pos, button, false));
                }
                vec![
                    Step::of(vec![egui::Event::PointerMoved(pos)]),
                    Step::of(events),
                    Step::of(vec![egui::Event::PointerGone]),
                ]
            };
            match button.as_deref().unwrap_or("primary") {
                "primary" if widget.click => Ok(vec![Step::of(vec![action(
                    widget,
                    accesskit::Action::Click,
                )])]),
                "primary" => Ok(pointer(1, egui::PointerButton::Primary)),
                "secondary" => Ok(pointer(1, egui::PointerButton::Secondary)),
                "double" => Ok(pointer(2, egui::PointerButton::Primary)),
                _ => Err(bad(
                    "The button is \"primary\", \"secondary\", or \"double\".",
                )),
            }
        }
        Command::UiType { text, target } => {
            let mut list = Vec::new();
            if let Some(widget) = find(widgets, target)? {
                list.push(Step::of(vec![action(widget, accesskit::Action::Focus)]));
            }
            list.push(Step::of(vec![egui::Event::Text(text.clone())]));
            Ok(list)
        }
        Command::UiKey { key, modifiers } => {
            let key = egui::Key::from_name(key)
                .ok_or_else(|| bad("No such key. Use a name such as Enter, Escape, Tab, or A."))?;
            let mut held = egui::Modifiers::NONE;
            for name in modifiers {
                held |= match name.to_ascii_lowercase().as_str() {
                    "ctrl" | "control" => egui::Modifiers::CTRL,
                    "shift" => egui::Modifiers::SHIFT,
                    "alt" | "option" => egui::Modifiers::ALT,
                    "command" | "cmd" => egui::Modifiers::COMMAND,
                    _ => {
                        return Err(bad(
                            "A modifier is \"ctrl\", \"shift\", \"alt\", or \"command\".",
                        ));
                    }
                };
            }
            let event = |pressed| egui::Event::Key {
                key,
                physical_key: None,
                pressed,
                repeat: false,
                modifiers: held,
            };
            Ok(vec![Step::of(vec![
                egui::Event::ModifiersChanged(held),
                event(true),
                event(false),
                egui::Event::ModifiersChanged(egui::Modifiers::NONE),
            ])])
        }
        Command::UiScroll { target, dx, dy } => {
            let pos = find(widgets, target)?.map_or_else(|| screen.center(), |w| w.rect.center());
            Ok(vec![
                Step::of(vec![egui::Event::PointerMoved(pos)]),
                Step::of(vec![egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    #[expect(
                        clippy::cast_precision_loss,
                        reason = "a scroll of some thousand points"
                    )]
                    delta: egui::vec2(*dx as f32, *dy as f32),
                    phase: egui::TouchPhase::Move,
                    source: egui::MouseWheelSource::Unknown,
                    modifiers: egui::Modifiers::NONE,
                }]),
            ])
        }
        _ => Err(bad("This is not a window request.")),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use thinwire_core::control::Replier;

    use super::*;

    /// A window with a button, a text field, and a label.
    struct Window {
        ctx: egui::Context,
        clicks: usize,
        text: String,
    }

    impl Window {
        fn new() -> Self {
            let ctx = egui::Context::default();
            ctx.set_fonts(egui::FontDefinitions::default());
            Self {
                ctx,
                clicks: 0,
                text: String::new(),
            }
        }

        fn frame(&mut self) {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(400.0, 300.0),
                )),
                ..Default::default()
            };
            let ctx = self.ctx.clone();
            let mut output = ctx.run_ui(input, |ui| {
                if ui.button("Send").clicked() {
                    self.clicks += 1;
                }
                let field = ui.text_edit_singleline(&mut self.text);
                ui.ctx()
                    .accesskit_node_builder(field.id, |node| node.set_label("Message"));
                ui.label("Ada");
            });
            output.textures_delta.clear();
        }

        fn ask(&mut self, command: Command) -> Reply {
            let (replier, reply) = Replier::channel();
            let slot: Slot = Arc::new(Mutex::new(Some(replier)));
            queue(&self.ctx, command, slot);
            for _ in 0..8 {
                self.frame();
                if let Ok(reply) = reply.try_recv() {
                    return reply;
                }
            }
            panic!("no reply");
        }
    }

    fn named(name: &str) -> Target {
        Target {
            name: Some(name.to_owned()),
            ..Target::default()
        }
    }

    #[test]
    fn the_tree_lists_named_widgets_in_reading_order() {
        let mut window = Window::new();
        let Reply::UiTree { widgets } = window.ask(Command::UiTree) else {
            panic!("not a tree");
        };
        let names: Vec<&str> = widgets.iter().map(|w| w.name.as_str()).collect();
        let send = names.iter().position(|n| *n == "Send").expect("button");
        let ada = names.iter().position(|n| *n == "Ada").expect("label");
        assert!(send < ada, "{names:?}");
        let button = &widgets[send];
        assert_eq!(button.role, "Button");
        assert!(button.actions.contains(&"click".to_owned()));
        assert!(button.width > 0.0 && button.height > 0.0);
    }

    #[test]
    fn a_click_and_typed_text_act_as_the_user() {
        let mut window = Window::new();
        assert!(matches!(
            window.ask(Command::UiClick {
                target: named("Send"),
                button: None,
            }),
            Reply::Done
        ));
        assert_eq!(window.clicks, 1);
        assert!(matches!(
            window.ask(Command::UiType {
                text: "hi there".into(),
                target: named("Message"),
            }),
            Reply::Done
        ));
        assert_eq!(window.text, "hi there");
        // A pointer click reaches the button too.
        assert!(matches!(
            window.ask(Command::UiClick {
                target: named("Send"),
                button: Some("double".into()),
            }),
            Reply::Done
        ));
        assert!(window.clicks >= 2, "{}", window.clicks);
    }

    #[test]
    fn a_missing_widget_or_key_is_an_error_and_no_input() {
        let mut window = Window::new();
        let code = |reply| match reply {
            Reply::Error { code, .. } => Some(code),
            _ => None,
        };
        assert_eq!(
            code(window.ask(Command::UiClick {
                target: named("Nobody"),
                button: None,
            })),
            Some(ErrorCode::NotFound)
        );
        assert_eq!(
            code(window.ask(Command::UiKey {
                key: "NoSuchKey".into(),
                modifiers: Vec::new(),
            })),
            Some(ErrorCode::BadRequest)
        );
        assert_eq!(window.clicks, 0);
    }
}
