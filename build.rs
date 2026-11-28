// Gives the Windows executables their icon. Build scripts run on the host, so ask cargo about the target.
fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/icon.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        // shortcut: needs rc.exe from the Windows SDK (MSVC builds have it) or windres for -gnu,
        // commit a prebuilt .res if a supported setup lacks both
        winresource::WindowsResource::new()
            .set_icon("assets/icon.ico")
            .compile()
            .expect("embed assets/icon.ico in the executable");
    }
}
