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
/// closes it.
fn input_value_list(caps: &[u8]) -> Option<&[u8]> {
    let open = field_open(caps, b"60")?;
    let len = caps[open..].iter().position(|&b| b == b')')?;
    Some(&caps[open..open + len])
}

/// Where a `key(value)` field's value starts (just past its `(`), or `None` when
/// the string has no such field.
///
/// Two rules, both because monitors write this string by hand: the key is matched
/// case-insensitively, and it has to begin a token. A key in the middle of a
/// longer token belongs to that token - the `60` of a model string's `2760` is not
/// a feature code, and neither is the `model` of a name like `Supermodel`.
fn field_open(caps: &[u8], key: &[u8]) -> Option<usize> {
    (key.len()..caps.len())
        .find(|&open| {
            caps[open - key.len()..open].eq_ignore_ascii_case(key)
                && caps[open] == b'('
                && (open == key.len() || !caps[open - key.len() - 1].is_ascii_alphanumeric())
        })
        .map(|open| open + 1)
}

/// The name a monitor publishes about itself, from the `model(...)` field of its
/// capability string: `Some("PG32UCWM")`. `None` when the string has no such field
/// or the field is empty.
///
/// This is the one place a Windows box ever says what the panel on the desk is.
/// The WinAPI backend reads no EDID, so `DisplayInfo::model_name` is `None` for
/// every monitor and each one enumerates as "Generic PnP Monitor": on a desk with
/// two panels the only difference between them is this string, which the monitor
/// sends back itself. No SetupAPI, registry key or EDID block is involved, so
/// there is nothing to fail except the DDC read that produced `caps`.
///
/// The field ends at the paren that closes it, found by counting depth rather than
/// by taking the first `)`. A model name with a `(` in it is therefore carried
/// whole (`model(Ultra(32)Wide)` reads as `Ultra(32)Wide`), including one inside
/// the quotes some monitors wrap the name in. That matters because a name is not
/// decoration here: it is what selects the panel, and a name truncated at the wrong
/// paren either matches nothing or matches the other monitor. A `(` that is never
/// closed leaves the depth above zero, and the answer is `None` - no name sends the
/// caller to its probing fallback, a wrong name does not.
pub fn model_name(caps: &[u8]) -> Option<String> {
    let open = field_open(caps, b"model")?;

    // Depth 1 is the `(` that `field_open` stopped on; the field ends where a `)`
    // brings it back to zero.
    let mut depth = 1usize;
    let mut end = None;
    for (n, &byte) in caps[open..].iter().enumerate() {
        match byte {
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    end = Some(n);
                    break;
                }
            }
            _ => {}
        }
    }
    // `end` counts from `open`, where the enumeration started.
    let mut name = caps[open..open + end?].trim_ascii();

    // Some panels quote the name. Only a matching pair around a non-empty rest is a
    // quote: a name that merely starts or ends with one keeps it.
    if name.len() >= 2 && matches!(name[0], b'"' | b'\'') && name.last() == Some(&name[0]) {
        name = name[1..name.len() - 1].trim_ascii();
    }
    if name.is_empty() {
        return None;
    }
    // MCCS says ASCII and most panels obey. Lossy rather than `from_utf8(..).ok()`
    // because a panel that puts a vendor byte in its own name is still naming
    // itself, and dropping the name over it would put the app back to guessing.
    Some(String::from_utf8_lossy(name).into_owned())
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

    /// The point of the whole function: the ASUS names itself in the string a
    /// Windows box cannot get any other name from.
    #[test]
    fn reads_the_model_the_pg32ucwm_publishes() {
        assert_eq!(
            model_name(b"(prot(mon) model(PG32UCWM) vcp(60(0F 11 12 1A)))").as_deref(),
            Some("PG32UCWM")
        );
    }

    #[test]
    fn a_model_name_keeps_its_spaces() {
        assert_eq!(
            model_name(b"model(ASUS PG32UCWM) vcp(60(0F))").as_deref(),
            Some("ASUS PG32UCWM")
        );
    }

    /// An empty field is no name: `model()` and `model(  )` and a quoted empty
    /// string all have to come back `None`, because a name of `""` is a substring
    /// of every other panel's name and would match the wrong one.
    #[test]
    fn an_empty_model_field_is_not_a_name() {
        assert_eq!(model_name(b"model()"), None);
        assert_eq!(model_name(b"model(  )"), None);
        assert_eq!(model_name(b"model(\"\")"), None);
    }

    #[test]
    fn a_string_without_a_model_field_has_no_name() {
        assert_eq!(model_name(b"(prot(monitor) type(led) vcp(60(0F)))"), None);
        assert_eq!(model_name(b""), None);
    }

    /// A `(` inside the name must not end the field, so the closing paren is found
    /// by depth. The quoted form is what a panel that puts a paren in its name
    /// actually sends; unparenthesised, the name would be cut in half and the other
    /// half would read as more fields.
    #[test]
    fn a_paren_inside_the_name_does_not_end_the_field() {
        assert_eq!(
            model_name(b"model(\"Ultra (32) Wide\") vcp(60(0F))").as_deref(),
            Some("Ultra (32) Wide")
        );
        assert_eq!(
            model_name(b"model(Ultra(32)Wide)").as_deref(),
            Some("Ultra(32)Wide")
        );
        // An unclosed `(` gives no answer at all rather than half a name.
        assert_eq!(model_name(b"model(Ultra(32)"), None);
    }

    /// Quotes and padding are both things panels do, and neither is part of the
    /// name. A lone quote at one end is not a pair and stays.
    #[test]
    fn quotes_and_whitespace_are_trimmed_off_the_name() {
        assert_eq!(
            model_name(b"model(  \"PG32UCWM\"  )").as_deref(),
            Some("PG32UCWM")
        );
        assert_eq!(model_name(b"model('VG279')").as_deref(), Some("VG279"));
    }

    /// A `model` in the middle of a longer token is part of that token, exactly as
    /// for a feature code: without this, `supermodel(Junk)` would be read as a name.
    #[test]
    fn a_model_field_cannot_start_mid_token() {
        assert_eq!(model_name(b"supermodel(Junk)"), None);
        assert_eq!(model_name(b"MODEL(PG32UCWM)").as_deref(), Some("PG32UCWM"));
    }
}
