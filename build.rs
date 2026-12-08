//! Windows resource embedding.
//!
//! The icon, the dialog template, the application manifest and the version
//! strings live in the PE resource section, not in Rust: `IDI_APP` is what the
//! tray icon loads at runtime and `IDD_MAIN` is the template
//! `CreateDialogParamW` instantiates, so the .rc is part of the program and a
//! resource that failed to compile has to be a build failure rather than a
//! dialog that never appears.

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

    // The .rc holds the version as literals; refuse to build when they disagree
    // with the crate. Cheaper and more honest than threading macros through the
    // resource compiler, which cannot take a quoted string on the command line.
    check_rc_version();

    // Fail loudly rather than shipping an iconless, dialogless exe by accident:
    // a missing windres/rc.exe is a broken build environment, not a tolerable
    // warning, and `manifest_required` also reports "compiler not found".
    if let Err(e) =
        embed_resource::compile("windows/monswitch.rc", embed_resource::NONE).manifest_required()
    {
        panic!("compiling windows/monswitch.rc failed: {e}");
    }
}

/// `windows/monswitch.rc` stamps the version Explorer shows. It has to match the
/// crate, and `CARGO_PKG_VERSION` is the only place a release bumps it, so the
/// build fails with the exact lines to change instead of shipping an exe whose
/// properties pane lies about the build it came from.
fn check_rc_version() {
    let rc = std::fs::read_to_string("windows/monswitch.rc")
        .expect("windows/monswitch.rc is part of the program, not an optional extra");

    // Four numeric parts, right-padded: "0.2.1" -> 0,2,1,0. A pre-release suffix
    // is cut at the first non-digit, because FILEVERSION accepts numbers only.
    let version = std::env::var("CARGO_PKG_VERSION").unwrap_or_default();
    let mut parts = ["0", "0", "0", "0"];
    for (index, part) in version.split('.').take(4).enumerate() {
        parts[index] = part
            .split(|c: char| !c.is_ascii_digit())
            .next()
            .unwrap_or("0");
    }
    let numeric = parts.join(",");
    let dotted = parts.join(".");

    for expected in [
        format!("FILEVERSION {numeric}"),
        format!("PRODUCTVERSION {numeric}"),
        format!("VALUE \"FileVersion\", \"{dotted}\""),
        format!("VALUE \"ProductVersion\", \"{dotted}\""),
    ] {
        if !rc.contains(&expected) {
            panic!(
                "windows/monswitch.rc is out of step with Cargo.toml: expected it to contain\n  {expected}\n\
                 Update the version block in that file (four literals) whenever the crate version changes."
            );
        }
    }
}
