//! eframe application: draws the core view and sends user intents to the core.

mod a11y;
mod attach;
mod audio;
mod auth;
mod bot_keyboard;
mod call;
mod chat_details;
mod chat_find;
mod control;
mod dock;
mod emoji_picker;
mod emoji_table;
mod files;
mod forward;
mod icons;
#[cfg(test)]
mod inbox_keys;
mod link_card;
mod link_preview;
mod links;
mod login;
#[cfg(target_os = "macos")]
mod macos_menu;
mod mention;
mod menu_bar;
mod message_menu;
mod message_search;
mod motion;
mod os_theme;
#[cfg(any(feature = "signal-local", feature = "whatsapp-web"))]
mod pairing_qr;
mod photos;
mod reduce_motion;
#[cfg(feature = "signal-local")]
mod signal_gate;
mod split;
pub mod startup;
mod switcher;
mod theme;
mod theme_mode;
mod thread_layout;
mod typing;
mod ui;
mod ui_control;
#[cfg(all(test, feature = "ui-snapshots"))]
mod ui_snapshots;
#[cfg(test)]
mod ui_tests;
mod unlink;
mod update_prompt;
#[cfg(feature = "video")]
mod video;
mod welcome;
#[cfg(feature = "whatsapp-web")]
mod whatsapp_gate;

use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use eframe::egui;
use thinwire_core::notify::NotifyKey;
use thinwire_core::{Core, CoreConfig, Intent};
use thinwire_notify::{BadgeCount, NetworkWatch, Notifier};
use thinwire_protocol::CallHub;

pub use theme::install as install_theme;
pub use theme::install_system_emoji;
pub use theme_mode::apply as apply_theme;
pub use thinwire_core::settings::Settings;

/// Longest wait for TDLib to close before the window closes anyway. The
/// adapters derive their own shutdown bounds from this limit.
const SHUTDOWN_TIMEOUT: Duration = thinwire_protocol::APP_CLOSE_LIMIT;
/// Wait after the close deadline before the watchdog flushes and exits.
/// The normal exit path needs at most the notification flush, the badge
/// flush, and [`EXIT_FLOOR`] inside this window, so the watchdog does not
/// cut it short.
const WATCHDOG_MARGIN: Duration = Duration::from_millis(1500);
// The watchdog never cuts the normal exit path short.
const _: () = assert!(
    WATCHDOG_MARGIN.as_millis()
        > NOTIFY_FLUSH_LIMIT.as_millis() + BADGE_FLUSH_LIMIT.as_millis() + EXIT_FLOOR.as_millis()
);
/// From the close deadline until the watchdog calls `process::exit`.
/// It waits [`WATCHDOG_MARGIN`], runs the keychain flush, then sleeps
/// [`EXIT_FLOOR`]. The single-instance lock stays held until that exit, so
/// [`startup::LOCK_WAIT`] includes this whole interval.
const WATCHDOG_LOCK_HOLD: Duration = WATCHDOG_MARGIN.saturating_add(EXIT_FLOOR);
const _: () =
    assert!(WATCHDOG_LOCK_HOLD.as_millis() == WATCHDOG_MARGIN.as_millis() + EXIT_FLOOR.as_millis());
/// Exit code when the watchdog ends the process. The user asked to close,
/// so it is a normal exit.
const WATCHDOG_EXIT_CODE: i32 = 0;
/// Idle repaint step (10 Hz). The change signal wakes the window at once for
/// core changes. This timer covers what the core does not see: the OS
/// light/dark switch in System mode (ADR 0005), the OS reduce-motion
/// setting on macOS and Windows, the close deadline, and a forum notice
/// that still waits for its topic row. `logic` calls `pump` on each frame.
/// That call ends the notice wait (`HELD_TOPIC_NOTICE_WAIT`).
const IDLE_REPAINT: Duration = Duration::from_millis(100);

/// What to do on a stop signal (SIGTERM, SIGINT, or Ctrl+C).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SignalAction {
    /// First signal: close the window through the close gate, as the button does.
    CloseWindow,
    /// A later signal: the user insists. Exit now, without the TDLib close.
    ExitNow,
}

const fn on_stop_signal(seen_before: u32) -> SignalAction {
    if seen_before == 0 {
        SignalAction::CloseWindow
    } else {
        SignalAction::ExitNow
    }
}

/// Exit code for a forced exit after a second stop signal (128 + SIGINT).
const FORCED_EXIT_CODE: i32 = 130;

/// Turn stop signals into a window close, so the close gate closes TDLib.
/// Without this, a desktop logout or `kill` ends the process with TDLib open.
fn close_on_stop_signal(runtime: &tokio::runtime::Handle, ctx: egui::Context) {
    runtime.spawn(async move {
        let Some(mut signals) = StopSignals::install() else {
            tracing::warn!("stop signal handlers were not installed");
            return;
        };
        let mut seen = 0;
        while signals.recv().await {
            match on_stop_signal(seen) {
                SignalAction::CloseWindow => {
                    tracing::info!("stop signal; closing the window");
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    ctx.request_repaint();
                }
                SignalAction::ExitNow => {
                    tracing::warn!("second stop signal; exiting without closing Telegram");
                    std::process::exit(FORCED_EXIT_CODE);
                }
            }
            seen += 1;
        }
    });
}

/// SIGTERM and SIGINT on Unix. Ctrl+C elsewhere.
#[cfg(unix)]
struct StopSignals {
    terminate: tokio::signal::unix::Signal,
    interrupt: tokio::signal::unix::Signal,
}

#[cfg(unix)]
impl StopSignals {
    fn install() -> Option<Self> {
        use tokio::signal::unix::{SignalKind, signal};
        Some(Self {
            terminate: signal(SignalKind::terminate()).ok()?,
            interrupt: signal(SignalKind::interrupt()).ok()?,
        })
    }

    /// `false` when the signal stream ended.
    async fn recv(&mut self) -> bool {
        tokio::select! {
            got = self.terminate.recv() => got.is_some(),
            got = self.interrupt.recv() => got.is_some(),
        }
    }
}

#[cfg(not(unix))]
struct StopSignals;

#[cfg(not(unix))]
impl StopSignals {
    fn install() -> Option<Self> {
        Some(Self)
    }

    async fn recv(&mut self) -> bool {
        tokio::signal::ctrl_c().await.is_ok()
    }
}

/// What to do with a window close request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CloseAction {
    Allow,
    /// Hide the window, keep the process, and send `Shutdown` once.
    HoldAndShutdown,
    Hold,
}

/// Bring a running window forward.
///
/// On Wayland, winit 0.30 cannot raise a window, so also ask for
/// attention, as a notification click does (#173).
fn show_commands(wayland: bool) -> Vec<egui::ViewportCommand> {
    let mut commands = vec![
        egui::ViewportCommand::Visible(true),
        egui::ViewportCommand::Minimized(false),
        egui::ViewportCommand::Focus,
    ];
    if wayland {
        commands.push(egui::ViewportCommand::RequestUserAttention(
            egui::UserAttentionType::Informational,
        ));
    }
    commands
}

/// The window commands for a close request.
///
/// The first close hides the window at once, so nobody clicks close again
/// while the clients close. winit cannot hide a window on Wayland
/// (`set_visible` does nothing there), so on Wayland the window is
/// minimized instead. A later close only cancels the close again.
fn close_commands(action: CloseAction, wayland: bool) -> Vec<egui::ViewportCommand> {
    match action {
        CloseAction::Allow => Vec::new(),
        CloseAction::HoldAndShutdown => {
            let mut commands = vec![
                egui::ViewportCommand::CancelClose,
                egui::ViewportCommand::Visible(false),
            ];
            if wayland {
                commands.push(egui::ViewportCommand::Minimized(true));
            }
            commands
        }
        CloseAction::Hold => vec![egui::ViewportCommand::CancelClose],
    }
}

/// The window is a Wayland surface. Only there `Visible(false)` does nothing.
fn is_wayland(frame: &eframe::Frame) -> bool {
    use winit::raw_window_handle::{HasWindowHandle as _, RawWindowHandle};
    frame
        .window_handle()
        .is_ok_and(|handle| matches!(handle.as_raw(), RawWindowHandle::Wayland(_)))
}

/// End the process at `close_deadline + WATCHDOG_LOCK_HOLD` if it still runs.
///
/// The close gate is polled only in `logic()`, and `logic()` runs only on a
/// repaint. A hidden or minimized window may get no repaint: on Wayland,
/// winit holds `RedrawRequested` until the compositor sends a frame
/// callback, and a compositor may send none to a hidden surface. Then
/// neither the stopped check nor the deadline would fire, and a hidden
/// process would stay forever. This thread needs no repaint. In the normal
/// case the process exits first and the thread dies with it.
///
/// The thread wakes after [`WATCHDOG_MARGIN`], runs `before_exit`, then
/// sleeps [`EXIT_FLOOR`] before `exit`. That last sleep is part of
/// [`WATCHDOG_LOCK_HOLD`]: the lock is still held while it runs.
fn spawn_exit_watchdog(
    close_deadline: Instant,
    before_exit: impl FnOnce() + Send + 'static,
    exit: impl FnOnce() + Send + 'static,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("thinwire-exit-watchdog".into())
        .spawn(move || {
            sleep_until(close_deadline + WATCHDOG_MARGIN);
            tracing::warn!("the window did not finish closing in time; ending the process");
            before_exit();
            std::thread::sleep(EXIT_FLOOR);
            exit();
        })
}

fn sleep_until(at: Instant) {
    loop {
        let left = at.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        std::thread::sleep(left);
    }
}

/// The first close: one `Shutdown`, then the exit watchdog. Returns `true`
/// when the watchdog runs.
fn begin_first_close(
    core: &mut Core,
    deadline: Instant,
    start_watchdog: impl FnOnce(&mut Core, Instant) -> bool,
) -> bool {
    core.dispatch(Intent::Shutdown);
    start_watchdog(core, deadline)
}

/// Start the exit watchdog once. `flush` is the keychain hook from the core.
/// The watchdog sleeps [`EXIT_FLOOR`] after `flush` returns, before it exits.
/// Returns `true` when a watchdog runs.
fn arm_exit_watchdog(
    armed: &mut bool,
    flush: impl FnOnce() + Send + 'static,
    close_deadline: Instant,
) -> bool {
    arm_watchdog_with(armed, || {
        spawn_exit_watchdog(close_deadline, flush, || {
            std::process::exit(WATCHDOG_EXIT_CODE);
        })
    })
}

/// `armed` is set only when the thread started. If the thread cannot start
/// (the process is out of threads), log it and return `false`: the caller
/// then keeps the window on screen (see [`window_action`]).
fn arm_watchdog_with(
    armed: &mut bool,
    spawn: impl FnOnce() -> std::io::Result<std::thread::JoinHandle<()>>,
) -> bool {
    if *armed {
        return true;
    }
    match spawn() {
        Ok(_) => {
            *armed = true;
            true
        }
        Err(error) => {
            tracing::error!(
                %error,
                "the exit watchdog did not start; the window stays open until the clients stop"
            );
            false
        }
    }
}

/// The close action the window shows. A hidden window may get no repaint
/// (Wayland), and then only the watchdog ends the process. Without a
/// watchdog the first close does not hide the window: it stays on screen,
/// `logic()` keeps running, and the close gate closes it when the clients
/// stopped or at its deadline, as before #238 (Codex r4216328525).
const fn window_action(action: CloseAction, watchdog: bool) -> CloseAction {
    match action {
        CloseAction::HoldAndShutdown if !watchdog => CloseAction::Hold,
        action => action,
    }
}

/// Holds the window open until TDLib closed cleanly, or until a deadline.
///
/// An exit while TDLib runs aborts the process and can damage its database.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CloseGate {
    Open,
    Waiting { deadline: Instant },
    Done,
}

impl CloseGate {
    fn on_close_requested(&mut self, now: Instant) -> CloseAction {
        match *self {
            Self::Open => {
                *self = Self::Waiting {
                    deadline: now + SHUTDOWN_TIMEOUT,
                };
                CloseAction::HoldAndShutdown
            }
            Self::Waiting { .. } => CloseAction::Hold,
            Self::Done => CloseAction::Allow,
        }
    }

    /// The close deadline while the gate waits.
    const fn deadline(&self) -> Option<Instant> {
        match *self {
            Self::Waiting { deadline } => Some(deadline),
            Self::Open | Self::Done => None,
        }
    }

    /// `true` once: the window may close now.
    fn poll(&mut self, now: Instant, stopped: bool) -> bool {
        match *self {
            Self::Waiting { deadline } if stopped || now >= deadline => {
                if !stopped {
                    tracing::warn!("adapters did not close in time; closing the window anyway");
                }
                *self = Self::Done;
                true
            }
            Self::Open | Self::Waiting { .. } | Self::Done => false,
        }
    }
}

/// Least time the runtime gets at exit, so the last keychain flush can start.
const EXIT_FLOOR: Duration = Duration::from_millis(200);
/// Runtime budget at exit when no close deadline was recorded.
const EXIT_DEFAULT: Duration = Duration::from_secs(1);

/// Time left for the runtime at exit: up to the close deadline, never below
/// [`EXIT_FLOOR`]. A blocked keychain task cannot hold the exit longer.
fn exit_budget(deadline: Option<Instant>, now: Instant) -> Duration {
    deadline
        .map_or(EXIT_DEFAULT, |deadline| {
            deadline.saturating_duration_since(now)
        })
        .max(EXIT_FLOOR)
}

/// Native thinwire window. Protocol and keychain work stay in the core,
/// off the UI thread.
pub struct ThinwireApp {
    core: Core,
    /// Owns the tokio worker threads. Taken at exit for a bounded
    /// `shutdown_timeout` (a plain drop waits for every blocking task, for
    /// example a stuck keychain call).
    runtime: Option<tokio::runtime::Runtime>,
    /// The close gate's deadline; it bounds the runtime shutdown at exit.
    exit_deadline: Option<Instant>,
    intents: Vec<Intent>,
    player: audio::Player,
    /// The call: its window, its ringtone, and its devices (ADR 0019).
    call: call::CallWindow,
    last_os_theme: Option<egui::Theme>,
    close_gate: CloseGate,
    /// The exit watchdog runs. Started once, on the first close.
    watchdog: bool,
    /// OS notifications on their own thread (#32).
    notifier: Notifier,
    /// The unread count on the Dock icon or the launcher entry (#513).
    badge: BadgeCount,
    /// The cost of the network, for the automatic media download.
    network: NetworkWatch,
    updates: thinwire::update::Updates,
    /// The native menu bar. macOS only.
    #[cfg(target_os = "macos")]
    native_menu: Option<macos_menu::NativeMenu>,
    /// Chats of clicked notifications. The notifier thread fills it.
    clicks: Arc<Mutex<Vec<NotifyKey>>>,
    last_focus: Option<bool>,
    last_unread: Option<u32>,
}

impl ThinwireApp {
    #[must_use]
    pub fn new(settings: Settings, ctx: &egui::Context) -> Self {
        let runtime = tokio::runtime::Runtime::new().expect("tokio runtime for protocol adapters");
        // The media of a call goes through this hub, between the helper
        // adapter of an account and the call window (ADR 0019).
        let calls = CallHub::default();
        let hub = calls.clone();
        let config = CoreConfig::new(settings).with_helper_builder(Arc::new(
            move |account, phone: &Arc<_>, paths: &_| {
                account_helper_adapter(account, phone, paths, &hub)
            },
        ));
        #[cfg(feature = "telegram-calls")]
        let config = {
            let parts = thinwire_protocol::TelegramCalls::new();
            // The app has the camera and shows the pictures.
            #[cfg(feature = "video")]
            let parts = parts.with_pictures(calls.clone());
            config.with_telegram_calls(parts)
        };
        let core = Core::with_replacement_adapters(runtime.handle(), config, |phone, settings| {
            replacement_adapters(phone, settings, &calls)
        });
        repaint_on_change(&runtime, &core, ctx.clone());
        close_on_stop_signal(runtime.handle(), ctx.clone());
        let wake = ctx.clone();
        startup::listen_for_show(move || wake.request_repaint());
        let wake = ctx.clone();
        startup::listen_for_control(move || wake.request_repaint());
        let clicks = Arc::new(Mutex::new(Vec::new()));
        let clicked = Arc::clone(&clicks);
        let wake = ctx.clone();
        let notifier = Notifier::spawn(move |key| {
            lock(&clicked).push(key);
            wake.request_repaint();
        });
        let updates = thinwire::update::Updates::start(ctx.clone());
        link_preview::install(ctx);
        let wake = ctx.clone();
        let network = NetworkWatch::start(move || wake.request_repaint());
        #[cfg(target_os = "macos")]
        let native_menu = {
            macos_menu::wake_on_event(ctx);
            macos_menu::NativeMenu::install(updates.build())
        };
        Self {
            core,
            runtime: Some(runtime),
            exit_deadline: None,
            intents: Vec::new(),
            player: audio::Player::new(),
            call: call::CallWindow::new(calls),
            last_os_theme: None,
            close_gate: CloseGate::Open,
            watchdog: false,
            notifier,
            badge: BadgeCount::new(),
            network,
            updates,
            #[cfg(target_os = "macos")]
            native_menu,
            clicks,
            last_focus: None,
            last_unread: None,
        }
    }

    /// Send a window focus change to the core. `logic()` calls it before
    /// `pump()`, so a live message of this frame sees the new focus
    /// (#87 review).
    fn update_focus(&mut self, ctx: &egui::Context) {
        let focused = ctx.input(|input| {
            let event = input.events.iter().rev().find_map(|event| match event {
                egui::Event::WindowFocused(focused) => Some(*focused),
                _ => None,
            });
            resolve_focus(input.viewport().focused, event, self.last_focus)
        });
        if self.last_focus != Some(focused) {
            self.last_focus = Some(focused);
            if !focused {
                self.player.pause_gifs();
            }
            self.core.dispatch(Intent::WindowFocus(focused));
        }
    }

    /// Notification clicks become intents (#32).
    /// A show with no click leaves this empty: the window stays put.
    /// `logic()` calls it, because a hidden window must hear the click too.
    fn notification_intents(&mut self, ctx: &egui::Context) {
        let clicked = std::mem::take(&mut *lock(&self.clicks));
        let (raise, opens) = notification_clicks(&clicked);
        if raise {
            for _ in &opens {
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                // `Focus` raises the window on X11, macOS, and Windows. On
                // Wayland, winit 0.30 cannot raise it: ask for attention, so the
                // taskbar entry highlights (#173).
                ctx.send_viewport_cmd(egui::ViewportCommand::RequestUserAttention(
                    egui::UserAttentionType::Informational,
                ));
            }
        }
        for open in opens {
            self.core.dispatch(open);
        }
    }

    /// "thinwire (3)" while 3 chats that are not muted have unread
    /// messages (#32). Sent only when the count changes.
    fn update_title(&mut self, ctx: &egui::Context) {
        let unread = self.core.view().unread_total();
        if self.last_unread != Some(unread) {
            self.last_unread = Some(unread);
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(window_title(unread)));
        }
    }

    /// The count of unread chats on the Dock icon or the launcher entry
    /// (#513), for the chats that are not muted. `BadgeCount` sends only a new count.
    /// A close removes the badge: the process can live for some seconds
    /// after its window is gone. `logic()` calls it, on the main thread,
    /// also while the window is hidden.
    fn update_badge(&mut self) {
        let count = if self.close_gate == CloseGate::Open {
            self.core.view().badge_count()
        } else {
            0
        };
        self.badge.set(count);
    }

    /// Hide the window on the first close and hold the process until the
    /// clients stopped, then close. The watchdog ends the process if this
    /// never runs again while the window is hidden.
    fn handle_close(&mut self, ctx: &egui::Context, frame: &eframe::Frame) {
        if ctx.input(|input| input.viewport().close_requested()) {
            let now = Instant::now();
            let action = self.close_gate.on_close_requested(now);
            let mut watchdog_runs = true;
            if action == CloseAction::HoldAndShutdown {
                // The gate is no longer Open. Tell the listener now, including
                // when the window stays up because the watchdog did not start.
                // A later ask then hears `closing` and waits for the lock. If
                // this ran only after the window was hidden, that ask would
                // hear `shown`, the other process would exit, and the show
                // below would be dropped.
                startup::mark_closing();
                let deadline = self
                    .close_gate
                    .deadline()
                    .expect("HoldAndShutdown sets the close deadline");
                self.exit_deadline = Some(deadline);
                let watchdog = &mut self.watchdog;
                watchdog_runs = begin_first_close(&mut self.core, deadline, |core, deadline| {
                    let flush = core.keychain_flush_hook();
                    arm_exit_watchdog(watchdog, flush, deadline)
                });
            }
            let shown = window_action(action, watchdog_runs);
            let wayland = shown == CloseAction::HoldAndShutdown && is_wayland(frame);
            for command in close_commands(shown, wayland) {
                ctx.send_viewport_cmd(command);
            }
            if shown == CloseAction::HoldAndShutdown {
                // The Dock icon and Cmd-Tab entry go now, not at the exit.
                // `logic()` runs on the main thread, which AppKit needs.
                dock::hide_icon();
            }
        }
        if self.close_gate.poll(Instant::now(), self.core.stopped()) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            // The next pass reads the close: do not wait for the idle tick.
            ctx.request_repaint();
        }
    }

    /// Run the commands of the menu bar and the update check of Settings.
    fn run_menu_commands(&mut self, ctx: &egui::Context) {
        #[cfg(target_os = "macos")]
        let commands = macos_menu::take_commands();
        #[cfg(not(target_os = "macos"))]
        let commands: Vec<menu_bar::MenuCommand> = Vec::new();
        let rail_collapsed = self.core.view().rail_collapsed();
        for command in &commands {
            match command.effect(rail_collapsed) {
                menu_bar::MenuEffect::Intent(intent) => self.core.dispatch(intent),
                menu_bar::MenuEffect::CheckForUpdates => {
                    self.updates.act(thinwire::update::Action::CheckNow);
                }
                menu_bar::MenuEffect::OpenSettings => menu_bar::request_open_settings(ctx),
                menu_bar::MenuEffect::FocusSearch => menu_bar::request_focus_search(ctx),
                menu_bar::MenuEffect::OpenSwitcher => switcher::open(ctx),
                menu_bar::MenuEffect::OpenUrl(url) => links::open_url(url),
                menu_bar::MenuEffect::Quit => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
            }
        }
        if menu_bar::take_update_check(ctx) {
            self.updates.act(thinwire::update::Action::CheckNow);
        }
        #[cfg(target_os = "macos")]
        if let Some(menu) = &mut self.native_menu {
            if !commands.is_empty() {
                menu.invalidate();
            }
            let view = self.core.view();
            menu.sync(view.rail_collapsed(), view.theme());
        }
    }

    /// A second launch asked to show this window. The listener thread only
    /// wakes us; the viewport commands run here, on the UI thread.
    fn raise_for_show(&mut self, ctx: &egui::Context, frame: &eframe::Frame) {
        if self.close_gate != CloseGate::Open {
            // Shutdown already started, so the show cannot be honored. Drop
            // it. A `shown` reply that was already sent cannot be taken back
            // here. The listener reads the closing flag immediately before it
            // replies, and this frame handles close before show. A reply that
            // left before that read can still be dropped. Closing that gap
            // needs the UI to confirm the show before the listener replies.
            let _ = startup::take_show();
            return;
        }
        if !startup::take_show() {
            return;
        }
        for command in show_commands(is_wayland(frame)) {
            ctx.send_viewport_cmd(command);
        }
    }
}

/// Longest wait at exit for the last notification dismisses.
const NOTIFY_FLUSH_LIMIT: Duration = Duration::from_millis(500);
/// Longest wait at exit until the launcher has the cleared unread count
/// (#513). The close already removed the badge, so this wait is short.
const BADGE_FLUSH_LIMIT: Duration = Duration::from_millis(200);

/// Window focus for the notification rules. The platform value wins, then
/// the last focus event of this frame, then the last known value. Unknown
/// at start counts as unfocused, so the open chat still notifies where a
/// platform reports no focus (qa L4).
fn resolve_focus(reported: Option<bool>, event: Option<bool>, last: Option<bool>) -> bool {
    reported.or(event).or(last).unwrap_or(false)
}

/// The adapters of this build that take the place of the MIT stubs.
///
/// WhatsApp (`whatsapp-web`) and Signal (`signal-local`) are MIT helper
/// adapters: each AGPL client runs in its own helper process
/// (`thinwire-whatsapp-helper`, `thinwire-signal-helper`), and this app does
/// not link it (ADR 0013).
fn replacement_adapters(
    _phone: &Arc<thinwire_protocol::WhatsAppPhoneVault>,
    _settings: &Settings,
    _calls: &CallHub,
) -> Vec<Box<dyn thinwire_protocol::ProtocolAdapter>> {
    vec![
        #[cfg(feature = "whatsapp-web")]
        Box::new(with_calls(
            thinwire_protocol::whatsapp_helper_adapter(
                Arc::clone(_phone),
                _settings
                    .whatsapp_helper()
                    .map(std::path::Path::to_path_buf),
            ),
            thinwire_protocol::ProtocolId::WhatsApp,
            _calls,
        )),
        #[cfg(feature = "signal-local")]
        Box::new(thinwire_protocol::signal_helper_adapter(
            _settings.signal_helper().map(std::path::Path::to_path_buf),
        )),
    ]
}

/// Give the adapter the bus of its account, when this build has the devices
/// of a call. Without the bus, the account offers no call.
#[cfg(feature = "whatsapp-web")]
fn with_calls(
    adapter: thinwire_protocol::HelperAdapter,
    account: thinwire_protocol::ProtocolId,
    calls: &CallHub,
) -> thinwire_protocol::HelperAdapter {
    if call::AVAILABLE {
        adapter.with_calls(calls.bus(account))
    } else {
        adapter
    }
}

/// The helper adapter of a WhatsApp or Signal account after account 0
/// (ADR 0014). Each one starts its own helper with `--account n`. `None` in
/// a build without that protocol.
fn account_helper_adapter(
    account: thinwire_protocol::ProtocolId,
    _phone: &Arc<thinwire_protocol::WhatsAppPhoneVault>,
    _paths: &thinwire_core::HelperPaths,
    _calls: &CallHub,
) -> Option<Box<dyn thinwire_protocol::ProtocolAdapter>> {
    match account.kind() {
        #[cfg(feature = "whatsapp-web")]
        thinwire_protocol::ProtocolKind::WhatsApp => Some(Box::new(with_calls(
            thinwire_protocol::whatsapp_helper_adapter_for(
                Arc::clone(_phone),
                _paths.whatsapp.clone(),
                account.slot(),
            ),
            account,
            _calls,
        ))),
        #[cfg(feature = "signal-local")]
        thinwire_protocol::ProtocolKind::Signal => Some(Box::new(
            thinwire_protocol::signal_helper_adapter_for(_paths.signal.clone(), account.slot()),
        )),
        _ => None,
    }
}

/// Window title with the unread count of chats that are not muted.
fn window_title(unread: u32) -> String {
    if unread == 0 {
        "thinwire".into()
    } else {
        format!("thinwire ({unread})")
    }
}

/// A click raises the window and opens that chat.
/// No click: neither. Showing a notification does not fill `clicks`.
fn notification_clicks(clicks: &[NotifyKey]) -> (bool, Vec<Intent>) {
    if clicks.is_empty() {
        return (false, Vec::new());
    }
    let open = clicks
        .iter()
        .cloned()
        .map(Intent::OpenFromNotification)
        .collect();
    (true, open)
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Repaint when the core changes, so an idle window needs no poll timer.
fn repaint_on_change(runtime: &tokio::runtime::Runtime, core: &Core, ctx: egui::Context) {
    let mut signal = core.signal();
    runtime.spawn(async move {
        while signal.changed().await {
            ctx.request_repaint();
        }
    });
}

impl eframe::App for ThinwireApp {
    /// The Edit items of the menu bar take ⌘C, ⌘V, ... before the window
    /// sees the key. Give egui the events of those key presses here, so the
    /// focused text field reads them in this frame.
    #[cfg(target_os = "macos")]
    fn raw_input_hook(&mut self, _ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        let edits = macos_menu::take_edits();
        if !edits.is_empty() {
            menu_bar::push_edit_events(raw_input, &edits, menu_bar::read_clipboard);
        }
    }

    fn logic(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        self.update_focus(ctx);
        self.core.pump();
        self.run_menu_commands(ctx);
        self.handle_close(ctx, frame);
        self.update_badge();
        // eframe runs no `ui()` for a hidden or a covered window. So the
        // notifications, their clicks, and the title go out from here.
        self.notification_intents(ctx);
        self.notifier.send(self.core.take_notify());
        self.update_title(ctx);
        // A call goes on while the window is hidden, but not while it closes.
        let open = self.close_gate == CloseGate::Open;
        for intent in self.call.drive(ctx, &self.core.view(), open) {
            self.core.dispatch(intent);
        }
        if let Some(url) = self.core.take_open_url() {
            links::open_url(&url);
        }
        if let Some(cost) = self.network.changed() {
            self.core.dispatch(Intent::SetNetworkCost(cost));
        }
        self.raise_for_show(ctx, frame);
        control::serve(&mut self.core, ctx, self.close_gate != CloseGate::Open);
        if theme_mode::follow_os_live(ctx, self.core.view().theme(), &mut self.last_os_theme) {
            ctx.request_repaint();
        }
        // Some platforms send no theme event. logic() still runs when the
        // window is hidden after a repaint request.
        if self.updates.prompt() == thinwire::update::Prompt::QuitToInstall {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        ctx.request_repaint_after(IDLE_REPAINT);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let view = self.core.view();
        self.player.sync(view.selected_messages());
        let mut hints = ui::Hints::from_view(&view);
        menu_bar::set_about_build(ui.ctx(), self.updates.build());
        self.call.bar(ui, &view, &mut self.intents);
        ui::draw(ui, &view, &mut hints, &mut self.player, &mut self.intents);
        ui::draw_other_pane(ui, &mut self.core, &mut self.player, &mut self.intents);
        self.call
            .overlay(ui.ctx(), &self.core.view(), &mut self.intents);
        // Clear a hint only after its widget used it (qa L1).
        hints.settle(&mut self.core);
        for intent in self.intents.drain(..) {
            self.core.dispatch(intent);
        }
        // A chat that opened in this frame drops its notification now.
        self.notifier.send(self.core.take_notify());
        update_prompt::draw(ui, &self.updates);
    }

    /// Safety net for an exit that skipped the close gate. The window is gone,
    /// so a short block here does not freeze the UI.
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        if self.close_gate != CloseGate::Done && !self.core.stopped() {
            let deadline = *self
                .exit_deadline
                .get_or_insert_with(|| Instant::now() + SHUTDOWN_TIMEOUT);
            self.core
                .block_until_stopped(deadline.saturating_duration_since(Instant::now()));
        }
        self.finish_exit();
    }
}

impl ThinwireApp {
    /// Last step at exit: try the keychain flush first, then stop the runtime
    /// within the close deadline instead of waiting for every blocking task.
    fn finish_exit(&mut self) {
        self.player.shutdown();
        self.call.shutdown();
        // Each send with no answer yet is named in the log (protocol and
        // chat id, never the text), so none ends without a trace.
        self.core.log_unfinished_sends();
        // Shutdown queued a dismiss for each shown notification: send them,
        // and give the OS a short time, so none stays after exit.
        self.notifier.send(self.core.take_notify());
        self.notifier.flush(NOTIFY_FLUSH_LIMIT);
        // No unread count stays on the Dock or the launcher after exit.
        self.badge.clear(BADGE_FLUSH_LIMIT);
        self.core.flush_keychain();
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_timeout(exit_budget(self.exit_deadline, Instant::now()));
        }
    }
}

impl Drop for ThinwireApp {
    /// Safety net when `on_exit` did not run: still no unbounded wait.
    fn drop(&mut self) {
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_timeout(exit_budget(self.exit_deadline, Instant::now()));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use thinwire_core::ProtocolId;

    use super::*;

    #[test]
    fn a_second_launch_shows_the_window_and_wayland_asks_for_attention() {
        assert_eq!(
            show_commands(false),
            vec![
                egui::ViewportCommand::Visible(true),
                egui::ViewportCommand::Minimized(false),
                egui::ViewportCommand::Focus,
            ]
        );
        assert_eq!(
            show_commands(true),
            vec![
                egui::ViewportCommand::Visible(true),
                egui::ViewportCommand::Minimized(false),
                egui::ViewportCommand::Focus,
                egui::ViewportCommand::RequestUserAttention(egui::UserAttentionType::Informational,),
            ]
        );

        let app = include_str!("mod.rs");
        let logic = &app[app.find("fn logic(").expect("logic")..];
        let logic = &logic[..logic.find("\n    }\n").expect("end")];
        let close = logic.find("self.handle_close(").expect("close first");
        let raise = logic
            .find("self.raise_for_show(")
            .expect("show after close");
        assert!(
            close < raise,
            "a close in this frame hides the window before a show can undo it"
        );
        let raise_fn = &app[app.find("fn raise_for_show(").expect("raise")..];
        let raise_fn = &raise_fn[..raise_fn.find("\n    }\n").expect("end")];
        assert!(raise_fn.contains("close_gate != CloseGate::Open"));
        assert!(raise_fn.contains("show_commands("));
        let close_fn = &app[app.find("fn handle_close(").expect("close")..];
        let close_fn = &close_fn[..close_fn.find("fn raise_for_show(").expect("next")];
        let action_at = close_fn
            .find("if action == CloseAction::HoldAndShutdown")
            .expect("first close");
        let mark_at = close_fn
            .find("startup::mark_closing()")
            .expect("mark closing");
        let window_at = close_fn.find("window_action(").expect("window action");
        assert!(
            action_at < mark_at && mark_at < window_at,
            "the listener hears closing as soon as shutdown starts, even when the window stays up"
        );
        assert!(
            raise_fn.contains("confirm the show"),
            "the residual shown-then-drop race stays documented"
        );
    }

    #[test]
    fn voice_playback_starts_after_pump_and_stops_on_exit() {
        let app = include_str!("mod.rs");
        let logic = &app[app.find("fn logic(").expect("logic")..];
        let logic = &logic[..logic.find("\n    }\n").expect("end")];
        assert!(logic.contains("self.core.pump()"));
        let ui = &app[app.find("fn ui(&mut self").expect("ui")..];
        let ui = &ui[..ui.find("\n    fn on_exit(").expect("on_exit")];
        let sync = ui.find("self.player.sync(").expect("sync");
        let draw = ui.find("ui::draw(").expect("draw");
        assert!(sync < draw, "a finished download can start before paint");
        let finish = &app[app.find("fn finish_exit(").expect("finish")..];
        let finish = &finish[..finish.find("impl Drop").expect("drop")];
        assert!(finish.contains("self.player.shutdown()"));
    }

    /// eframe 0.38 calls only `logic()` while the window is hidden or
    /// covered. A notification that waits for `ui()` shows only when the
    /// user looks at the window again.
    #[test]
    fn a_hidden_window_still_notifies_and_hears_the_click() {
        let app = include_str!("mod.rs");
        let logic = &app[app.find("fn logic(").expect("logic")..];
        let logic = &logic[..logic.find("\n    }\n").expect("end")];
        let pump = logic.find("self.core.pump()").expect("pump");
        let click = logic
            .find("self.notification_intents(ctx)")
            .expect("a click opens its chat");
        let send = logic
            .find("self.notifier.send(self.core.take_notify())")
            .expect("notifications go to the OS");
        assert!(pump < click && click < send, "after the new messages");
        assert!(logic.contains("self.update_title(ctx)"));
    }

    #[test]
    fn a_notification_show_without_a_click_does_not_raise_the_window() {
        let (raise, opens) = notification_clicks(&[]);
        assert!(!raise, "showing a notification does not raise the window");
        assert!(opens.is_empty(), "and does not change the open chat");

        let key = NotifyKey {
            protocol: ProtocolId::Telegram,
            conversation_id: "telegram:2".into(),
            topic: None,
        };
        let (raise, opens) = notification_clicks(std::slice::from_ref(&key));
        assert!(raise);
        assert_eq!(opens, vec![Intent::OpenFromNotification(key)]);
    }

    #[test]
    fn the_first_close_hides_the_window_and_starts_the_shutdown() {
        let start = Instant::now();
        let mut gate = CloseGate::Open;
        let action = gate.on_close_requested(start);
        assert_eq!(action, CloseAction::HoldAndShutdown);
        assert_eq!(gate.deadline(), Some(start + SHUTDOWN_TIMEOUT));
        assert_eq!(
            close_commands(action, false),
            vec![
                egui::ViewportCommand::CancelClose,
                egui::ViewportCommand::Visible(false),
            ],
            "the process stays, the window goes"
        );
        assert_eq!(
            close_commands(action, true),
            vec![
                egui::ViewportCommand::CancelClose,
                egui::ViewportCommand::Visible(false),
                egui::ViewportCommand::Minimized(true),
            ],
            "Wayland cannot hide a window: minimize it"
        );

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let mut core = Core::new(
            runtime.handle(),
            CoreConfig::new(Settings::in_memory()).with_memory_secrets(),
        );
        let deadline = start + SHUTDOWN_TIMEOUT;
        let mut watched = None;
        begin_first_close(&mut core, deadline, |core, at| {
            assert_eq!(
                core.view().status_text,
                "Closing…",
                "Shutdown is dispatched before the watchdog starts"
            );
            watched = Some(at);
            true
        });
        assert_eq!(watched, Some(deadline), "the watchdog starts once");
    }

    /// Codex r4216328525: a watchdog thread that cannot start is logged, and
    /// the first close then keeps the window on screen, so `logic()` keeps
    /// polling the close gate and the deadline still closes the window.
    #[test]
    fn a_watchdog_that_cannot_start_keeps_the_window_open() {
        let mut armed = false;
        let started = arm_watchdog_with(&mut armed, || {
            Err(std::io::Error::new(
                std::io::ErrorKind::OutOfMemory,
                "no thread",
            ))
        });
        assert!(!started);
        assert!(!armed, "no watchdog runs");

        let start = Instant::now();
        let mut gate = CloseGate::Open;
        let action = gate.on_close_requested(start);
        assert_eq!(action, CloseAction::HoldAndShutdown);
        let shown = window_action(action, started);
        assert_eq!(shown, CloseAction::Hold);
        for wayland in [false, true] {
            assert_eq!(
                close_commands(shown, wayland),
                vec![egui::ViewportCommand::CancelClose],
                "no hide, no minimize: the window keeps its repaints"
            );
        }
        // The window-driven close path still ends the process.
        assert!(!gate.poll(start + SHUTDOWN_TIMEOUT / 2, false));
        assert!(
            gate.poll(start + SHUTDOWN_TIMEOUT, false),
            "the deadline closes it"
        );

        // A watchdog that starts hides the window as before.
        assert_eq!(
            window_action(CloseAction::HoldAndShutdown, true),
            CloseAction::HoldAndShutdown
        );
        assert_eq!(window_action(CloseAction::Hold, false), CloseAction::Hold);
        assert_eq!(window_action(CloseAction::Allow, false), CloseAction::Allow);
    }

    #[test]
    fn a_started_watchdog_is_armed_once() {
        let mut armed = false;
        let mut spawns = 0;
        for _ in 0..2 {
            assert!(arm_watchdog_with(&mut armed, || {
                spawns += 1;
                std::thread::Builder::new().spawn(|| {})
            }));
        }
        assert!(armed);
        assert_eq!(spawns, 1, "one watchdog thread");
    }

    #[test]
    fn a_second_close_is_a_no_op() {
        let start = Instant::now();
        let mut gate = CloseGate::Open;
        gate.on_close_requested(start);
        let later = start + SHUTDOWN_TIMEOUT / 2;
        let action = gate.on_close_requested(later);
        assert_eq!(action, CloseAction::Hold);
        assert_eq!(
            close_commands(action, false),
            vec![egui::ViewportCommand::CancelClose],
            "no second hide, no second Shutdown"
        );
        assert_eq!(
            gate.deadline(),
            Some(start + SHUTDOWN_TIMEOUT),
            "the deadline does not move"
        );
        assert_eq!(close_commands(CloseAction::Allow, true), Vec::new());
    }

    #[test]
    fn the_watchdog_ends_the_process_after_the_deadline_and_margin() {
        let (exited, exit) = std::sync::mpsc::channel();
        let (flushed, flush) = std::sync::mpsc::channel();
        let start = Instant::now();
        // A deadline already behind us: only the margin is left.
        let deadline = start.checked_sub(WATCHDOG_MARGIN).unwrap_or(start);
        let handle = spawn_exit_watchdog(
            deadline + Duration::from_millis(20),
            move || flushed.send(Instant::now()).expect("flush"),
            move || exited.send(Instant::now()).expect("exit"),
        )
        .expect("watchdog thread");
        let at = exit.recv_timeout(Duration::from_secs(5)).expect("exit ran");
        let flushed_at = flush.try_recv().expect("the flush runs before the exit");
        assert!(flushed_at <= at);
        // The exit is the margin plus the final EXIT_FLOOR sleep. Dropping
        // that sleep makes this fail, and LOCK_WAIT is tied to the same sum.
        assert!(at >= deadline + Duration::from_millis(20) + WATCHDOG_LOCK_HOLD);
        handle.join().expect("watchdog ends");
    }

    #[test]
    fn the_watchdog_waits_past_the_normal_exit_path() {
        let (exited, exit) = std::sync::mpsc::channel::<()>();
        let _handle = spawn_exit_watchdog(
            Instant::now(),
            || {},
            move || exited.send(()).expect("exit"),
        )
        .expect("watchdog thread");
        assert!(
            exit.recv_timeout(NOTIFY_FLUSH_LIMIT + EXIT_FLOOR).is_err(),
            "no exit while finish_exit may still run"
        );
        exit.recv_timeout(Duration::from_secs(5))
            .expect("exit after the margin");
    }

    #[test]
    fn close_waits_for_stopped_then_allows_the_next_request() {
        let start = Instant::now();
        let mut gate = CloseGate::Open;
        assert_eq!(gate.on_close_requested(start), CloseAction::HoldAndShutdown);
        assert!(matches!(gate, CloseGate::Waiting { .. }));
        assert_eq!(
            gate.on_close_requested(start),
            CloseAction::Hold,
            "one Shutdown only"
        );
        assert!(!gate.poll(start, false));
        assert!(gate.poll(start, true));
        assert!(!gate.poll(start, true), "close fires once");
        assert_eq!(gate.on_close_requested(start), CloseAction::Allow);
    }

    #[test]
    fn first_stop_signal_closes_the_window_and_a_second_one_exits() {
        assert_eq!(on_stop_signal(0), SignalAction::CloseWindow);
        assert_eq!(on_stop_signal(1), SignalAction::ExitNow);
        assert_eq!(on_stop_signal(5), SignalAction::ExitNow);
        let src = include_str!("mod.rs");
        let spawn = &src[src.find("fn close_on_stop_signal").expect("fn")..];
        let spawn = &spawn[..spawn.find("\n}\n").expect("end")];
        assert!(
            spawn.contains("ViewportCommand::Close"),
            "a signal goes through the same close gate as the button"
        );
        assert!(src.contains("SignalKind::terminate()"));
        assert!(src.contains("SignalKind::interrupt()"));
    }

    #[test]
    fn close_gives_up_after_the_deadline() {
        let start = Instant::now();
        let mut gate = CloseGate::Open;
        gate.on_close_requested(start);
        assert!(!gate.poll(start + SHUTDOWN_TIMEOUT / 2, false));
        assert!(gate.poll(start + SHUTDOWN_TIMEOUT, false));
        assert_eq!(gate, CloseGate::Done);
    }

    #[test]
    fn exit_budget_stays_within_the_close_deadline() {
        let now = Instant::now();
        assert_eq!(exit_budget(None, now), EXIT_DEFAULT);
        assert_eq!(
            exit_budget(Some(now + Duration::from_secs(3)), now),
            Duration::from_secs(3)
        );
        assert_eq!(
            exit_budget(Some(now), now + Duration::from_secs(2)),
            EXIT_FLOOR,
            "a passed deadline still gives the flush a short start"
        );
        assert!(exit_budget(Some(now + SHUTDOWN_TIMEOUT), now) <= SHUTDOWN_TIMEOUT);
    }

    #[test]
    fn exit_flushes_first_and_never_drops_the_runtime_unbounded() {
        let src = include_str!("mod.rs");
        let finish = &src[src.find("fn finish_exit(").expect("finish")..];
        let finish = &finish[..finish.find("\n    }\n").expect("end")];
        let flush = finish.find("flush_keychain()").expect("flush first");
        let stop = finish
            .find("shutdown_timeout(exit_budget(")
            .expect("bounded stop");
        assert!(
            flush < stop,
            "keychain flush attempt before the runtime stops"
        );
        assert!(src.contains("runtime: Option<tokio::runtime::Runtime>"));
        let drop = &src[src.find("impl Drop for ThinwireApp").expect("drop")..];
        assert!(drop.contains("shutdown_timeout(exit_budget("));
        let on_exit = &src[src.find("fn on_exit(").expect("on_exit")..];
        let on_exit = &on_exit[..on_exit.find("\n    }\n").expect("end")];
        assert!(on_exit.contains("self.finish_exit()"));
    }

    /// ADR 0005: System mode follows the OS while idle. Some platforms send
    /// no theme event, so `logic()` asks for a repaint on every frame (qa M1).
    #[test]
    fn idle_repaint_keeps_the_os_theme_follow_live() {
        assert_eq!(IDLE_REPAINT, Duration::from_millis(100));
        let src = include_str!("mod.rs");
        let logic = &src[src.find("fn logic(").expect("logic")..];
        let logic = &logic[..logic.find("\n    fn ").expect("next fn")];
        assert!(logic.contains("theme_mode::follow_os_live("));
        let repaint = logic
            .find("ctx.request_repaint_after(IDLE_REPAINT);")
            .expect("unconditional idle repaint");
        let line_start = logic[..repaint].rfind('\n').expect("line");
        assert_eq!(
            &logic[line_start + 1..repaint],
            "        ",
            "the idle repaint is not inside an if"
        );
    }
}
