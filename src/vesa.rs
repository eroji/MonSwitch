//! VESA Input Select (VCP 0x60): what a value is displayed as, and the list to
//! offer when the monitor will not say.
//!
//! Values are shown as plain decimal numbers, never as port names. A name has to
//! come from somewhere, and there is nowhere honest to get it from: the MCCS code
//! for "HDMI-2" is the same number on every panel and the socket it drives is not,
//! vendors reuse the upper values for their own ports, and a wrong port name on a
//! dropdown is worse than a bare number the user checks once against the OSD.

/// Every MCCS Input Select value, `0x01..=0x1B`, ascending.
///
/// This is the fallback a settings window offers when the monitor publishes no
/// capability string, and nothing more. It is a superset: every input of every
/// panel, including the composite, tuner and component values a modern KVM
/// monitor cannot have, so it is not a claim about the one on the desk. Whatever
/// the monitor's own `60(...)` list declares always replaces it. `0x00` is
/// deliberately absent - it means "no source" on some panels and "unset" in the
/// config, so it must never be something a user can pick.
const STANDARD_INPUTS: [u8; 27] = [
    0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0A, 0x0B, 0x0C, 0x0D, 0x0E, 0x0F, 0x10,
    0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1A, 0x1B,
];

/// The input values to offer when the monitor declares none, ascending.
pub fn standard_inputs() -> Vec<u8> {
    STANDARD_INPUTS.to_vec()
}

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

    /// The fallback list a monitor with no capability string gets: the ports a
    /// KVM switch is wired to have to be in it, `0x00` must never be, and the
    /// combo box reads top to bottom, so it has to be ascending.
    #[test]
    fn fallback_list_offers_the_mccs_values_in_order() {
        let inputs = standard_inputs();
        for value in [0x0F, 0x11, 0x12, 0x1A] {
            assert!(inputs.contains(&value), "0x{value:02X} is missing");
        }
        assert!(!inputs.contains(&0x00), "0x00 means unset, not an input");
        assert!(inputs.is_sorted());
    }
}
