//! Tells the linker what `ntgcalls-sys` does not: the system library that the
//! Windows ntgcalls needs, and where the macOS helper finds ntgcalls at run
//! time (ADR 0020).

use std::env;

/// The folder of the libraries in `Thinwire.app`, from `Contents/MacOS`.
const BUNDLE_RPATH: &str = "@executable_path/../Frameworks";

const MISSING_LIBRARY: &str = concat!(
    "set NTGCALLS_LIB_DIR and NTGCALLS_DYLIB for the shared ntgcalls library: ",
    "scripts/install-ntgcalls.sh prints both lines",
);

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=NTGCALLS_LIB_DIR");
    println!("cargo:rerun-if-env-changed=NTGCALLS_DYLIB");

    if env::var_os("CARGO_FEATURE_TELEGRAM_CALLS").is_none() {
        return;
    }
    match env::var("CARGO_CFG_TARGET_OS").as_deref() {
        // Boost.Process in ntgcalls calls `CommandLineToArgvW` and
        // `SHGetFileInfoW`.
        Ok("windows") => println!("cargo:rustc-link-lib=dylib=shell32"),
        Ok("macos") => link_shared_ntgcalls(),
        _ => {}
    }
}

/// No linker reads the static macOS library of ntgcalls 3.0.7: Apple's `ld`
/// stops with an assertion, and `lld` finds broken thread-local relocations.
/// So the macOS helper uses the shared library.
fn link_shared_ntgcalls() {
    let lib_dir = env::var("NTGCALLS_LIB_DIR").ok();
    let (Some(lib_dir), Some(_)) = (lib_dir, env::var_os("NTGCALLS_DYLIB")) else {
        panic!("{MISSING_LIBRARY}");
    };
    println!("cargo:rustc-link-arg=-Wl,-rpath,{BUNDLE_RPATH}");
    // For a build that is not in a bundle: a test, a local build, and Nix.
    // `scripts/bundle-ntgcalls-macos.sh` removes it from the release app.
    println!("cargo:rustc-link-arg=-Wl,-rpath,{lib_dir}");
}
