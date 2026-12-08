//! Parsing of the capabilities string a monitor reports for VCP 0x60.

/// The input values a capabilities string declares in its `60(...)` block,
/// sorted and deduped; empty when the monitor does not list 0x60.
///
/// Stub: the scanner arrives with Task 2.
pub fn parse_input_values(_caps: &[u8]) -> Vec<u8> {
    vec![]
}
