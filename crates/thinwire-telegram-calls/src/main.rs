//! `thinwire-telegram-calls-helper`: the media of one Telegram call
//! (ADR 0020).
//!
//! The app starts this program for one call. TDLib stays in the app. This
//! program opens the microphone and the speaker. Only the JSON lines of
//! `thinwire_ipc::CallReport` go to stdout. Logs go
//! to stderr, and they have no key, no address, and no media.

#[cfg(feature = "telegram-calls")]
mod call;

use clap::Parser;

#[cfg(feature = "telegram-calls")]
const VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), " (telegram-calls)");
#[cfg(not(feature = "telegram-calls"))]
const VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), " (no client)");

/// Telegram call helper of thinwire. The thinwire app starts it.
#[derive(Parser)]
#[command(name = "thinwire-telegram-calls-helper", version = VERSION)]
struct Cli {
    /// Open no device: send a tone, and log when a tone comes back. Only
    /// for the process test.
    #[arg(long, hide = true)]
    test_tone: bool,
}

fn main() {
    let cli = Cli::parse();
    init_tracing();
    // `exit`, not a return: a read of stdin that still waits on its thread
    // must not keep the process alive.
    std::process::exit(run(&cli));
}

#[cfg(feature = "telegram-calls")]
fn run(cli: &Cli) -> i32 {
    match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        // The futures of ntgcalls stay on one thread.
        Ok(runtime) => {
            let code = tokio::task::LocalSet::new().block_on(&runtime, call::run(cli.test_tone));
            // A drop waits for the read of stdin, which ends only when the
            // app closes the pipe.
            runtime.shutdown_background();
            code
        }
        Err(error) => {
            tracing::error!(%error, "the tokio runtime did not start");
            5
        }
    }
}

#[cfg(not(feature = "telegram-calls"))]
fn run(_: &Cli) -> i32 {
    tracing::error!("this helper was built without telegram-calls: it has no client");
    3
}

/// Only thinwire targets, whatever `RUST_LOG` says.
fn init_tracing() {
    use tracing_subscriber::filter::{EnvFilter, FilterExt, filter_fn};
    use tracing_subscriber::prelude::*;
    let own = filter_fn(|metadata| metadata.target().starts_with("thinwire"));
    let layer = tracing_subscriber::fmt::layer()
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .with_filter(EnvFilter::from_default_env().and(own));
    tracing_subscriber::registry().with(layer).init();
}
