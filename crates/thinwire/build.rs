//! Puts the app icon into `thinwire.exe` (#485). On Linux and macOS, this
//! script does nothing: a cross build of the `.exe` from there has no icon.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    #[cfg(windows)]
    windows_icon();
}

/// Explorer, the taskbar, and the task manager read these values.
#[cfg(windows)]
fn windows_icon() {
    const ICON: &str = "assets/thinwire.ico";
    println!("cargo:rerun-if-changed={ICON}");
    winresource::WindowsResource::new()
        .set_icon(ICON)
        .set("FileDescription", "Thinwire")
        .set("ProductName", "Thinwire")
        .compile_for("thinwire")
        .expect("the Windows SDK compiles the icon resource");
}
