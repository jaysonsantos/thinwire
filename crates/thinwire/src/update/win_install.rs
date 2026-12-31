//! The Windows install of a newer nightly build.
//!
//! The app downloads the archive and its signature from the API addresses
//! of the nightly release, checks the ed25519 signature with the key in the
//! app, and unpacks the archive into the staging folder of the install
//! folder. Then it starts a copy of its own program as the installer and
//! closes. The installer waits for the app to end, puts the new files in
//! place, and starts the new app.

use std::fs;
use std::io::{self, IsTerminal, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use super::net::{ASSET_BYTES, https_bytes, stream_to, verify_file};
use super::release::Install;
use super::{
    APPLY_WINDOWS_FLAG, BAD_SIGNATURE, CHECK_FAILED, NOT_WRITABLE, PlainError, STAGING_DIR,
    SWAP_FAILED, machine, winapply,
};

const SIGNATURE_TIMEOUT: Duration = Duration::from_secs(30);
/// The time that the installer gives the app to close.
const QUIT_LIMIT: Duration = Duration::from_secs(60);
const APPLIER_NAME: &str = "apply.exe";
/// No console window for the installer.
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

pub(super) fn install(install: &Install) -> Result<(), PlainError> {
    let result = run_install(install);
    if let Err(error) = result {
        log_kind(match error {
            BAD_SIGNATURE => "bad_signature",
            NOT_WRITABLE | SWAP_FAILED => "swap_failed",
            _ => "check_failed",
        });
    }
    result
}

fn run_install(install: &Install) -> Result<(), PlainError> {
    if install.size == 0 || install.size > winapply::MAX_ARCHIVE {
        return Err(CHECK_FAILED);
    }
    let folder = install_folder().ok_or(SWAP_FAILED)?;
    let staging = folder.join(STAGING_DIR);
    if fs::create_dir_all(&staging).is_err() || !probe_writable(&folder) {
        return Err(NOT_WRITABLE);
    }
    let signature = https_bytes(&install.signature, ASSET_BYTES, 1024, SIGNATURE_TIMEOUT)?;
    let signature = String::from_utf8(signature).map_err(|_| BAD_SIGNATURE)?;
    let signature = machine::decode_signature(&signature).ok_or(BAD_SIGNATURE)?;
    let partial = staging.join("archive.tar.gz.partial");
    match stream_to(&install.archive, install.size, &partial) {
        Ok(written) if written == install.size => {}
        _ => {
            let _ = fs::remove_file(&partial);
            return Err(CHECK_FAILED);
        }
    }
    if verify_file(&partial, &signature).is_err() {
        let _ = fs::remove_file(&partial);
        return Err(BAD_SIGNATURE);
    }
    let unpacked = staging.join(&install.build);
    let result = winapply::unpack(&partial, &unpacked, &install.build);
    let _ = fs::remove_file(&partial);
    result?;
    spawn_applier(&folder, &staging, &unpacked)
}

/// The folder of the running program. It has `BUILD_ID`: the update check
/// runs only then.
fn install_folder() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let folder = exe.parent()?.to_path_buf();
    folder.join("BUILD_ID").is_file().then_some(folder)
}

fn probe_writable(folder: &Path) -> bool {
    let probe = folder.join(".thinwire-update-probe");
    let created = fs::File::create(&probe);
    let _ = fs::remove_file(&probe);
    created.is_ok()
}

/// Start a copy of this program as the installer. The copy is not one of
/// the files that the installer replaces.
fn spawn_applier(folder: &Path, staging: &Path, unpacked: &Path) -> Result<(), PlainError> {
    use std::os::windows::process::CommandExt;

    let exe = std::env::current_exe().map_err(|_| SWAP_FAILED)?;
    let applier = staging.join(APPLIER_NAME);
    fs::copy(&exe, &applier).map_err(|_| SWAP_FAILED)?;
    winapply::copy_libraries(folder, staging).map_err(|_| SWAP_FAILED)?;
    let mut command = Command::new(&applier);
    command
        .arg(APPLY_WINDOWS_FLAG)
        .arg(unpacked)
        .arg(folder)
        .current_dir(folder)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
    match command.spawn() {
        Ok(child) => {
            // The pipe closes when this process ends: that is the signal.
            std::mem::forget(child);
            Ok(())
        }
        Err(_) => Err(SWAP_FAILED),
    }
}

/// The installer process: wait for the app to end, replace the files, and
/// start the app again. The old app starts again when the swap fails.
pub(super) fn apply_and_relaunch(staged: &Path, folder: &Path) -> ! {
    if io::stdin().is_terminal() {
        std::process::exit(1);
    }
    let mut stdin = io::stdin().lock();
    let mut buf = [0u8; 256];
    loop {
        match stdin.read(&mut buf) {
            Ok(0) => break,
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    // The app holds the instance lock until it ends. The helpers end before
    // it lets go.
    let lock = thinwire_core::instance::InstanceLock::default_path().and_then(|path| {
        thinwire_core::instance::InstanceLock::acquire_until(&path, Instant::now() + QUIT_LIMIT)
            .ok()
    });
    let Some(lock) = lock else {
        // The app still runs: change nothing.
        log_kind("swap_failed");
        std::process::exit(1);
    };
    let swapped = winapply::swap(staged, folder);
    if swapped.is_err() {
        log_kind("swap_failed");
    }
    // The new app takes the lock itself.
    drop(lock);
    let started = Command::new(folder.join("thinwire.exe"))
        .current_dir(folder)
        .stdin(Stdio::null())
        .spawn()
        .is_ok();
    if !started {
        log_kind("swap_failed");
    }
    std::process::exit(if swapped.is_ok() && started { 0 } else { 1 });
}

fn log_kind(kind: &'static str) {
    tracing::warn!(target: "thinwire::update", kind);
}
