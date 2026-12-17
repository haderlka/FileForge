// Embeds the app icon (and version info) into fileforge.exe, so Explorer,
// the taskbar and shortcuts show it.
fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/icon.ico");
        res.set("FileDescription", "FileForge");
        res.set("ProductName", "FileForge");
        if let Err(e) = res.compile() {
            // Don't fail the build over a missing resource compiler; the
            // window icon is still set at runtime.
            println!("cargo:warning=could not embed the exe icon: {e}");
        }
    }
}
