//! Pure logic shared by the CLI and both native UIs. Nothing here touches a
//! platform API, so `cargo test --lib` runs anywhere.

pub mod caps;
pub mod config;
pub mod keycombo;
pub mod vesa;

#[cfg(test)]
mod tests {
    #[test]
    fn crate_links() {
        // Unknown values keep their hex form through Task 3 and beyond, so this
        // assertion stays true when the VESA table lands.
        assert_eq!(crate::vesa::describe(0x2A), "0x2A");
    }
}

/// The Windows application manifest is read by the side-by-side loader before
/// `main()` runs, so a shape it does not accept is an exe that never starts, and
/// the only message is a "side-by-side configuration is incorrect" dialog. None
/// of that is observable from a Linux or macOS host, and no build step validates
/// it either: the resource compiler copies the bytes without reading them. These
/// pins are the two details the v0.2.0 manifest got wrong, checked as text
/// because nothing else checks them at all.
#[cfg(test)]
mod manifest_tests {
    const MANIFEST: &str = include_str!("../windows/monswitch.manifest");

    #[test]
    fn is_a_well_formed_application_manifest() {
        assert!(
            MANIFEST.starts_with("<?xml"),
            "the loader wants the XML declaration first"
        );
        assert!(MANIFEST.contains("manifestVersion=\"1.0\""));
        assert!(MANIFEST.contains("urn:schemas-microsoft-com:asm.v1"));
        // Every element has to sit inside the root one. Matching the root's open
        // tag with its trailing space (and the empty form) keeps `<assemblyIdentity`
        // and `</dependentAssembly>` out of both tallies, so this really counts
        // assembly elements and nothing else.
        assert_eq!(
            MANIFEST.matches("<assembly ").count() + MANIFEST.matches("<assembly>").count(),
            MANIFEST.matches("</assembly>").count(),
            "unbalanced assembly element"
        );
    }

    #[test]
    fn asks_for_common_controls_v6() {
        // Exactly one dependency block: a second one is how a duplicated or
        // half-edited entry arrives, and the loader then binds whichever it likes.
        assert_eq!(MANIFEST.matches("<dependency>").count(), 1);
        assert!(MANIFEST.contains("name=\"Microsoft.Windows.Common-Controls\""));
        assert!(MANIFEST.contains("version=\"6.0.0.0\""));
        assert!(MANIFEST.contains("publicKeyToken=\"6595b64144ccf1df\""));
    }

    #[test]
    fn does_not_ask_for_elevation() {
        assert!(MANIFEST.contains("level=\"asInvoker\""));
        // v0.2.0 also carried a namespace override on this element (asm.v2 on
        // `trustInfo`, asm.v3 on `requestedPrivileges`). It parses as XML, it is
        // not in the schema the loader accepts, and the only symptom is that the
        // shipped exe will not start at all. mt.exe declares the namespace on
        // `trustInfo` alone and lets the elements inside it inherit.
        assert!(
            !MANIFEST.contains("<requestedPrivileges xmlns="),
            "the privilege element must inherit trustInfo's namespace: overriding it \
             here makes the loader reject the whole manifest"
        );
    }

    #[test]
    fn application_identity_has_no_language() {
        // `language="*"` means "every language of this dependency" and belongs on
        // the common-controls identity only. On the application identity it is
        // outside the accepted schema, and it is the second reason v0.2.0 failed
        // to start, so the whole file is only allowed to say it once.
        assert_eq!(MANIFEST.matches("language=\"*\"").count(), 1);
    }
}
