//! Human-readable names for VESA Input Select (VCP 0x60) values.

/// Name of an input value, e.g. `HDMI-1`. `None` for anything unmapped.
///
/// The list is the MCCS v2.2 set of Input Select values, kept in the short form
/// a combo box or popup has room for. USB-C is the one entry vendors have not
/// agreed on: `0x1A` is what the ASUS panels report, `0x1B` is what ddcutil's
/// monitor definitions use for DisplayPort-over-USB-C, so both are labelled and
/// both say the same thing to the user.
///
/// Anything past `0x1B` is left unnamed on purpose. Monitors reuse the upper
/// values for their own ports and a wrong port name is worse than a bare hex
/// value the user can check against the OSD; where the capability string carries
/// the monitor's own name for a value, that name wins over this table.
pub fn label(value: u8) -> Option<&'static str> {
    Some(match value {
        0x01 => "VGA-1",
        0x02 => "VGA-2",
        0x03 => "DVI-1",
        0x04 => "DVI-2",
        0x05 => "Composite-1",
        0x06 => "Composite-2",
        0x07 => "S-Video-1",
        0x08 => "S-Video-2",
        0x09 => "Tuner-1",
        0x0A => "Tuner-2",
        0x0B => "Tuner-3",
        0x0C => "Component-1",
        0x0D => "Component-2",
        0x0E => "Component-3",
        0x0F => "DisplayPort-1",
        0x10 => "DisplayPort-2",
        0x11 => "HDMI-1",
        0x12 => "HDMI-2",
        0x1A | 0x1B => "USB-C",
        _ => return None,
    })
}

/// The input values this module has a name for, ascending.
///
/// This is the fallback a settings window offers when the monitor publishes no
/// capability string, and nothing more: whatever the monitor's own `60(...)`
/// list declares always wins, because this list is every input of every panel,
/// not a claim about the one on the desk. `0x00` is deliberately absent - it
/// means "no source" on some panels and "unset" in the config, so it must never
/// be something a user can pick.
pub fn standard_inputs() -> Vec<u8> {
    (0x01..=0x1B)
        .filter(|value| label(*value).is_some())
        .collect()
}

/// Display form of an input value: its label when known, hex when not.
///
/// The hex always leads: it is what the user cross-checks in the OSD and what
/// they type into the free-form field when the capability string lists nothing.
/// The argument is the raw 16-bit VCP value, of which only a value that fits in
/// one byte can name an input source.
pub fn describe(value: u16) -> String {
    let hex = format!("0x{value:02X}");
    match u8::try_from(value).ok().and_then(label) {
        Some(name) => format!("{hex} {name}"),
        None => hex,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_the_standard_input_sources() {
        assert_eq!(describe(0x0F), "0x0F DisplayPort-1");
        assert_eq!(describe(0x11), "0x11 HDMI-1");
        assert_eq!(describe(0x12), "0x12 HDMI-2");
        assert_eq!(describe(0x1A), "0x1A USB-C");
        assert_eq!(describe(0x2A), "0x2A");
    }

    /// The fallback list a monitor with no capability string gets: the ports a
    /// KVM switch is wired to have to be in it, `0x00` must never be, and the
    /// combo box reads top to bottom, so it has to be ascending.
    #[test]
    fn fallback_list_offers_the_named_inputs_in_order() {
        let inputs = standard_inputs();
        for value in [0x0F, 0x11, 0x12, 0x1A] {
            assert!(inputs.contains(&value), "0x{value:02X} is missing");
        }
        assert!(!inputs.contains(&0x00), "0x00 means unset, not an input");
        assert!(inputs.is_sorted());
        // Nothing unnamed sneaks in: the list is exactly what `label` covers.
        assert!(inputs.iter().all(|value| label(*value).is_some()));
    }
}
