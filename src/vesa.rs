//! VESA Input Select (VCP 0x60): what a value is displayed as.
//!
//! Values are shown as plain decimal numbers, never as port names. A name has to
//! come from somewhere, and there is nowhere honest to get it from: the MCCS code
//! for "HDMI-2" is the same number on every panel and the socket it drives is not,
//! vendors reuse the upper values for their own ports, and a wrong port name on a
//! dropdown is worse than a bare number the user checks once against the OSD.
//!
//! There is deliberately no fallback list here: every MCCS input in one dropdown is
//! a claim about a panel this program failed to ask, and a wrong list is worse than
//! an empty field. An empty field says "this panel would not answer", which is true,
//! and the field accepts anything typed into it, so nothing is withheld by it.

/// The words a window puts where the input number is typed: the placeholder while
/// the field is empty, and the same example in the line Save says when what the
/// field holds is not a number. One decimal and one `0x` hex, so the accepted forms
/// are shown rather than described, and one string so the two can't drift.
pub const TYPED_HINT: &str = "17, or 0x11";

/// Display form of an input value: `15`, `26`. Plain decimal, no name, and it
/// never fails.
///
/// Decimal because it is what the config file, the log and the typed field all
/// use, and hex and decimal only look different to whoever wrote the spec. The
/// argument is the raw 16-bit VCP value: anything in `u16` is displayable, since
/// nothing here claims to know which of them are inputs.
pub fn describe(value: u16) -> String {
    value.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Values are the number the user typed, cross-checks and greps the log for,
    /// so `0x0F` is "15" and nothing else. In particular `describe(0x2A)`, a value
    /// no MCCS table names, is still just its number.
    #[test]
    fn shows_input_values_as_plain_decimal() {
        assert_eq!(describe(0x0F), "15");
        assert_eq!(describe(0x11), "17");
        assert_eq!(describe(0x12), "18");
        assert_eq!(describe(0x1A), "26");
        assert_eq!(describe(0x2A), "42");
    }
}
