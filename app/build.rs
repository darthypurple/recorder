//! On Windows, put the "H" icon and the app's name into recorder.exe, so
//! File Explorer, shortcuts and Start show them.

fn main() {
    println!("cargo:rerun-if-changed=assets/brand/hug-h.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let mut res = winresource::WindowsResource::new();
    res.set_icon("assets/brand/hug-h.ico")
        .set("ProductName", "Hug UI")
        .set("FileDescription", "Hug UI screen recorder");
    if let Err(e) = res.compile() {
        // A missing resource compiler only costs the icon, not the build.
        println!("cargo:warning=couldn't add the app icon to the exe: {e}");
    }
}
