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
