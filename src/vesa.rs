//! Human-readable names for VESA Input Select (VCP 0x60) values.

/// Name of an input value, e.g. `HDMI 1`. `None` for anything unmapped.
///
/// Stub: the table arrives with Task 3.
pub fn label(_value: u8) -> Option<&'static str> {
    None
}

/// Display form of an input value: its label when known, hex when not.
///
/// Stub: delegates to nothing until the table in Task 3 lands.
pub fn describe(value: u16) -> String {
    format!("0x{value:02X}")
}
