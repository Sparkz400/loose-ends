// Gives the Windows executables their icon. Build scripts run on the host, so ask cargo about the target.
fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/icon.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        // Needs rc.exe (MSVC), windres (-gnu) or llvm-rc (cross); without one the exe just gets no icon.
        if let Err(e) = winresource::WindowsResource::new().set_icon("assets/icon.ico").compile() {
            println!("cargo:warning=no exe icon embedded: {e}");
        }
    }
}
