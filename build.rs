//! Windows resource embedding.
//!
//! The icon, the dialog template and the version strings live in the PE resource
//! section, not in Rust: `IDI_APP` is what the tray icon loads at runtime and
//! `IDD_MAIN` is the template `CreateDialogParamW` instantiates, so the .rc is
//! part of the program and a resource that failed to compile has to be a build
//! failure rather than a dialog that never appears.

fn main() {
    // Keyed off the *target*, not the host: the Windows exe is cross-compiled
    // from Linux and macOS, where cfg!(windows) in this script is false.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    // All three inputs are read by the resource compiler, so all three have to
    // re-trigger it: without the manifest here, editing only the manifest would
    // leave the old resources in the linked exe.
    println!("cargo:rerun-if-changed=windows/monswitch.rc");
    println!("cargo:rerun-if-changed=windows/monswitch.manifest");
    println!("cargo:rerun-if-changed=icon.ico");

    // The dialog's edit and combo are common-control windows, and the capture
    // field is subclassed with `SetWindowSubclass`: both come from comctl32,
    // which windows-sys declares but does not ask the linker for.
    println!("cargo:rustc-link-lib=comctl32");

    // Fail loudly rather than shipping an iconless, dialogless exe by accident:
    // a missing windres/rc.exe is a broken build environment, not a tolerable
    // warning, and `manifest_required` also reports "compiler not found".
    if let Err(e) =
        embed_resource::compile("windows/monswitch.rc", embed_resource::NONE).manifest_required()
    {
        panic!("compiling windows/monswitch.rc failed: {e}");
    }
}
