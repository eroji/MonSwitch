//! Parsing of the capabilities string a monitor reports for VCP 0x60.

/// The input values a capabilities string declares in its `60(...)` block,
/// sorted and deduped; empty when the monitor does not list 0x60.
///
/// The grammar tolerated here is MCCS, which monitors treat as a convention
/// rather than a spec. The string is ASCII wrapped in an outer pair of parens,
/// feature codes inside `vcp(...)` are lowercase hex, the values inside a value
/// list are usually uppercase hex, some monitors fold the line at arbitrary
/// points, and some put their own names in the list (`60(0F 11 HDMI2)`). A name
/// cannot be told apart from a value by position, only by shape, so a token is a
/// value exactly when it is two ASCII hex digits.
///
/// Two failure modes are normal enough to be answers rather than errors: a
/// monitor with no Input Select at all (the feature is simply not listed), and
/// a read cut off mid-string by the transport's length limit (a value list with
/// no closing paren). Both return an empty list, which sends the caller to its
/// free-form hex field instead of offering inputs that may not exist.
pub fn parse_input_values(caps: &[u8]) -> Vec<u8> {
    let Some(list) = input_value_list(caps) else {
        return Vec::new();
    };

    let mut values: Vec<u8> = list
        .split(u8::is_ascii_whitespace)
        .filter_map(input_value)
        .collect();
    values.sort_unstable();
    values.dedup();
    values
}

/// The bytes between `60(` and the paren that closes it, or `None` when Input
/// Select is absent or the string ends before the list does.
///
/// MCCS value lists do not nest, so the first `)` after `60(` is the one that
/// closes it. The `60` has to begin a token: a `60` inside a longer name, like
/// the `2760` of a model string, is not a VCP code.
fn input_value_list(caps: &[u8]) -> Option<&[u8]> {
    let open = (0..caps.len()).find(|&i| {
        caps[i..].starts_with(b"60(") && (i == 0 || !caps[i - 1].is_ascii_alphanumeric())
    })? + b"60(".len();
    let len = caps[open..].iter().position(|&b| b == b')')?;
    Some(&caps[open..open + len])
}

/// A value token: two ASCII hex digits, either case, and nothing else.
fn input_value(token: &[u8]) -> Option<u8> {
    if token.len() != 2 || !token.iter().all(u8::is_ascii_hexdigit) {
        return None;
    }
    // The check above is over ASCII bytes, so the decode cannot fail here.
    u8::from_str_radix(std::str::from_utf8(token).ok()?, 16).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The real ASUS string, folded like a DDC/CI read delivers it.
    #[test]
    fn reads_the_four_inputs_from_the_pg32ucwm_caps() {
        let caps = b"(prot(mon)\n vcp(02 04 05 10 12 60(0F 11 12 1A) 62 ac)\n)";
        assert_eq!(parse_input_values(caps), vec![0x0F, 0x11, 0x12, 0x1A]);
    }

    #[test]
    fn missing_input_select_yields_empty_not_an_error() {
        assert!(parse_input_values(b"(vcp(02 04 10))").is_empty());
        assert!(parse_input_values(b"").is_empty());
        assert!(parse_input_values(b"60(0F 1").is_empty());
    }

    /// A `60` in the middle of a longer token is part of that token, not a
    /// feature code: without this, `model(PG2760(...))` would read as an input
    /// list and offer inputs the monitor does not have.
    #[test]
    fn a_feature_code_cannot_start_mid_token() {
        assert!(parse_input_values(b"model(PG2760(x)) vcp(02 10)").is_empty());
        assert!(parse_input_values(b"x60(0F 11)").is_empty());
    }

    #[test]
    fn names_inside_the_value_list_are_skipped() {
        assert_eq!(
            parse_input_values(b"vcp(60(0F 11 HDMI2))"),
            vec![0x0F, 0x11]
        );
    }
}
