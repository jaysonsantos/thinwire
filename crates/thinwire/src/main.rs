mod app;

use eframe::egui;
use tracing_subscriber::prelude::*;

fn main() -> eframe::Result<()> {
    // A command of the control endpoint (ADR 0016) opens no window and
    // takes no instance lock: it asks the thinwire that runs.
    match thinwire::cli::parse(std::env::args_os().skip(1)) {
        Ok(None) => {}
        Ok(Some(invocation)) => {
            init_command_tracing();
            std::process::exit(exit_status(thinwire::cli::run(invocation)));
        }
        Err(usage) => {
            eprintln!("{usage}");
            std::process::exit(2);
        }
    }
    init_tracing();
    if let Some(job) = thinwire::update::apply_from_args() {
        thinwire::update::apply_and_relaunch(job);
    }

    // One thinwire at a time. Taken before the window, the core, and any
    // protocol start. A copy that is still closing gets time to quit. A
    // copy that is running brings its window forward, and this process
    // exits without a window.
    let startup = match app::startup::first_try(
        thinwire_core::instance::InstanceLock::default_path(),
        std::time::Instant::now(),
    ) {
        app::startup::Launch::Shown => return Ok(()),
        app::startup::Launch::Start(startup) => startup,
    };

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size(startup.window_size())
            .with_title("thinwire")
            // Linux finds the desktop file and its icon by this id (#485).
            // eframe has no `persistence` feature here, so no folder has it.
            .with_app_id(thinwire_notify::APP_ID)
            .with_icon(window_icon()),
        renderer: eframe::Renderer::Glow,
        ..Default::default()
    };

    eframe::run_native(
        "thinwire",
        options,
        Box::new(|cc| {
            app::install_theme(&cc.egui_ctx);
            app::install_system_emoji(&cc.egui_ctx);
            let settings = app::Settings::load();
            // First paint follows the stored mode. Missing file → System (ADR 0005).
            app::apply_theme(&cc.egui_ctx, settings.theme());
            Ok(Box::new(app::startup::Shell::new(
                startup,
                settings,
                &cc.egui_ctx,
            )))
        }),
    )
}

/// The app icon, 256 px. `scripts/make-icons.sh` makes it from `icon.svg`.
const WINDOW_ICON_PNG: &[u8] = include_bytes!("../assets/icon-256.png");

/// The window and taskbar icon. A bad PNG gives the default icon, not a crash.
fn window_icon() -> egui::IconData {
    eframe::icon_data::from_png_bytes(WINDOW_ICON_PNG).unwrap_or_default()
}

/// `slack_morphism` logs the one-time Socket Mode URL. Presage and libsignal
/// log the provisioning URL. A more specific `RUST_LOG` directive wins over
/// `slack_morphism=off` on an `EnvFilter`, so this layer drops those targets
/// on its own. `mac_usernotifications` logs the path of a notification
/// picture. `ureq` (and `ureq_proto`) log the address of each request, and
/// `rustls` the server name: the link cards must not put a link in the log.
fn init_tracing() {
    use tracing_subscriber::filter::FilterExt;
    let layer = tracing_subscriber::fmt::layer()
        .with_filter(tracing_subscriber::EnvFilter::from_default_env().and(quiet_log_filter()));
    tracing_subscriber::registry().with(layer).init();
}

/// The logs of a control command go to stderr: stdout has the output of
/// the command, and for `thinwire mcp` only the protocol lines.
fn init_command_tracing() {
    use tracing_subscriber::filter::FilterExt;
    let layer = tracing_subscriber::fmt::layer()
        .with_writer(std::io::stderr)
        .with_filter(tracing_subscriber::EnvFilter::from_default_env().and(quiet_log_filter()));
    tracing_subscriber::registry().with(layer).init();
}

/// `ExitCode` has no number to give to `process::exit`.
fn exit_status(code: std::process::ExitCode) -> i32 {
    i32::from(code != std::process::ExitCode::SUCCESS)
}

fn quiet_log_filter()
-> tracing_subscriber::filter::FilterFn<impl Fn(&tracing::Metadata<'_>) -> bool> {
    tracing_subscriber::filter::filter_fn(|metadata: &tracing::Metadata<'_>| {
        let target = metadata.target();
        !target.starts_with("slack_morphism")
            && !target.starts_with("presage")
            && !target.starts_with("libsignal")
            && !target.starts_with("mac_usernotifications")
            && !target.starts_with("ureq")
            && !target.starts_with("rustls")
    })
}

#[cfg(test)]
mod tests {
    use std::io::{self, Write};
    use std::sync::{Arc, Mutex};

    use tracing_subscriber::prelude::*;

    use super::quiet_log_filter;

    #[derive(Clone)]
    struct Buf(Arc<Mutex<Vec<u8>>>);

    impl Write for Buf {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().expect("log buffer").extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_specific_rust_log_does_not_log_slack_morphism() {
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let writer = Buf(Arc::clone(&bytes));
        use tracing_subscriber::filter::FilterExt;
        let layer = tracing_subscriber::fmt::layer()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .with_filter(
                tracing_subscriber::EnvFilter::new("info,slack_morphism::socket_mode=debug")
                    .and(quiet_log_filter()),
            );
        let subscriber = tracing_subscriber::registry().with(layer);
        tracing::subscriber::with_default(subscriber, || {
            tracing::debug!(target: "slack_morphism::socket_mode", "wss://one-time.example");
            tracing::info!(target: "thinwire", "shell is up");
        });
        let output = String::from_utf8(bytes.lock().expect("log buffer").clone()).expect("utf8");
        assert!(!output.contains("wss://"), "{output}");
        assert!(output.contains("shell is up"), "{output}");
    }

    #[test]
    fn a_specific_rust_log_does_not_log_the_provisioning_url() {
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let writer = Buf(Arc::clone(&bytes));
        use tracing_subscriber::filter::FilterExt;
        let layer = tracing_subscriber::fmt::layer()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .with_filter(
                tracing_subscriber::EnvFilter::new(
                    "info,presage::manager=debug,libsignal::protocol=debug",
                )
                .and(quiet_log_filter()),
            );
        let subscriber = tracing_subscriber::registry().with(layer);
        tracing::subscriber::with_default(subscriber, || {
            tracing::debug!(target: "presage::manager", "sgnl://provision-do-not-log");
            tracing::debug!(target: "libsignal::protocol", "sgnl://provision-do-not-log");
            tracing::info!(target: "thinwire", "shell is up");
        });
        let output = String::from_utf8(bytes.lock().expect("log buffer").clone()).expect("utf8");
        assert!(!output.contains("sgnl://"), "{output}");
        assert!(output.contains("shell is up"), "{output}");
    }

    #[test]
    fn a_specific_rust_log_does_not_log_the_address_of_a_link_card() {
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let writer = Buf(Arc::clone(&bytes));
        use tracing_subscriber::filter::FilterExt;
        let layer = tracing_subscriber::fmt::layer()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .with_filter(tracing_subscriber::EnvFilter::new("trace").and(quiet_log_filter()));
        let subscriber = tracing_subscriber::registry().with(layer);
        tracing::subscriber::with_default(subscriber, || {
            tracing::debug!(target: "ureq::unversioned::resolver", "Resolved: private.example:443");
            tracing::trace!(target: "ureq_proto::client", "GET https://private.example/path");
            tracing::debug!(target: "rustls::client::hs", "private.example");
            tracing::info!(target: "thinwire", "shell is up");
        });
        let output = String::from_utf8(bytes.lock().expect("log buffer").clone()).expect("utf8");
        assert!(!output.contains("private.example"), "{output}");
        assert!(output.contains("shell is up"), "{output}");
    }
}

#[cfg(test)]
mod icon_tests {
    use super::*;

    #[test]
    fn the_window_icon_is_a_square_png() {
        let icon = eframe::icon_data::from_png_bytes(WINDOW_ICON_PNG).expect("icon PNG decodes");
        assert_eq!(icon.width, 256);
        assert_eq!(icon.width, icon.height);
        assert_eq!(icon.rgba.len(), 256 * 256 * 4);
    }

    #[test]
    fn the_macos_bundle_icon_is_an_icns_file() {
        let icns = include_bytes!("../assets/AppIcon.icns");
        assert_eq!(&icns[..4], b"icns");
    }

    #[test]
    fn the_windows_icon_has_each_size_of_the_shell() {
        let ico = include_bytes!("../assets/thinwire.ico");
        // Header: reserved 0, type 1 (icon), count. Then 16 bytes for each
        // image, with the width in the first byte (0 is 256 px).
        assert_eq!(&ico[..4], &[0, 0, 1, 0]);
        let count = usize::from(u16::from_le_bytes([ico[4], ico[5]]));
        let widths: Vec<u8> = (0..count).map(|image| ico[6 + image * 16]).collect();
        assert_eq!(widths, [16, 20, 24, 32, 40, 48, 64, 0]);
    }

    /// A Linux desktop joins the window, the desktop file, and the icon by
    /// one name. `scripts/linux-desktop-files.sh` puts these files in the
    /// Linux archive.
    #[test]
    fn the_linux_desktop_file_and_its_icons_have_the_app_id() {
        let id = thinwire_notify::APP_ID;
        let assets = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets");
        let share = assets.join("linux/share");
        let entry = share.join(format!("applications/{id}.desktop"));
        let entry = std::fs::read_to_string(entry).expect("desktop file with the app id");
        for line in [
            format!("Icon={id}"),
            format!("StartupWMClass={id}"),
            "Exec=thinwire".to_owned(),
        ] {
            assert!(entry.lines().any(|have| have == line), "missing {line}");
        }
        let icons = share.join("icons/hicolor");
        for size in [16, 22, 24, 32, 48, 64, 128, 256, 512] {
            let png = icons.join(format!("{size}x{size}/apps/{id}.png"));
            let png = std::fs::read(png).expect("icon with the app id");
            let icon = eframe::icon_data::from_png_bytes(&png).expect("icon PNG decodes");
            assert_eq!((icon.width, icon.height), (size, size));
        }
        let svg = std::fs::read(icons.join(format!("scalable/apps/{id}.svg")));
        assert_eq!(
            svg.expect("scalable icon with the app id"),
            std::fs::read(assets.join("icon.svg")).expect("icon source"),
            "run scripts/make-icons.sh"
        );
    }
}
