//! Windows resource embedding.
//!
//! The .exe icon and the FileDescription/ProductName strings live in the PE
//! resource section, not in the Rust code. `winresource` shells out to windres
//! (mingw, which is what the cross-compiled build uses) or rc.exe (native MSVC
//! builds) and picks the right tool for the target.

fn main() {
    // Keyed off the *target*, not the host: the Windows exe is cross-compiled
    // from Linux and macOS, where cfg!(windows) in this script is false.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    // Re-run only when the icon changes; the .rc itself is generated in memory.
    println!("cargo:rerun-if-changed=icon.ico");

    let mut res = winresource::WindowsResource::new();
    res.set_icon("icon.ico");
    res.set("FileDescription", "monswitch");
    res.set("ProductName", "monswitch");
    res.set("OriginalFilename", "monswitch.exe");

    // Fail loudly rather than shipping an iconless exe by accident: a missing
    // windres/rc.exe is a broken build environment, not a tolerable warning.
    if let Err(e) = res.compile() {
        panic!("embedding Windows resources from icon.ico failed: {e}");
    }
}
