//! Parsing and display of hotkey strings such as `ctrl+alt+shift+KeyM`.
//!
//! The config file and both native UIs speak one syntax: W3C `code` key names
//! with `ctrl`/`alt`/`shift`/`super` modifiers, which is exactly what
//! `global_hotkey::hotkey::HotKey::from_str` accepts. This module owns the
//! allow-list, so a combo the UI accepts is a combo the hotkey layer can
//! register, and [`KeyCombo::spec`] can be handed straight to `HotKey::from_str`
//! without a second parse failure the user cannot see the reason for.
//!
//! It lives in the library rather than the binary because it is pure: the key
//! names are checked against a table, not against a keyboard driver, so the
//! rules are testable on any host.

/// Every key name `global-hotkey`'s own parser resolves, in the canonical W3C
/// spelling it prints, space separated. `spec()` only emits a name from here, so
/// its output is parseable by construction, and `parse()` rejects everything
/// else with a message instead of registering a hotkey that never fires.
///
/// `Super` is deliberately absent: it is a real `Code` variant, but
/// `global-hotkey` reads the token as the Command/Windows modifier before it
/// ever looks at the key list, so it can never be the main key of a combo.
const KEYS: &str = concat!(
    "Backquote Backslash BracketLeft BracketRight Comma Digit0 Digit1 Digit2 Digit3 Digit4",
    "Digit5 Digit6 Digit7 Digit8 Digit9 Equal IntlBackslash IntlRo IntlYen KeyA KeyB KeyC",
    "KeyD KeyE KeyF KeyG KeyH KeyI KeyJ KeyK KeyL KeyM KeyN KeyO KeyP KeyQ KeyR KeyS KeyT",
    "KeyU KeyV KeyW KeyX KeyY KeyZ Minus Period Quote Semicolon Slash AltLeft AltRight",
    "Backspace CapsLock ContextMenu ControlLeft ControlRight Enter MetaLeft MetaRight",
    "ShiftLeft ShiftRight Space Tab Convert KanaMode Lang1 Lang2 Lang3 Lang4 Lang5",
    "NonConvert Delete End Help Home Insert PageDown PageUp ArrowDown ArrowLeft ArrowRight",
    "ArrowUp NumLock Numpad0 Numpad1 Numpad2 Numpad3 Numpad4 Numpad5 Numpad6 Numpad7",
    "Numpad8 Numpad9 NumpadAdd NumpadBackspace NumpadClear NumpadClearEntry NumpadComma",
    "NumpadDecimal NumpadDivide NumpadEnter NumpadEqual NumpadHash NumpadMemoryAdd",
    "NumpadMemoryClear NumpadMemoryRecall NumpadMemoryStore NumpadMemorySubtract",
    "NumpadMultiply NumpadParenLeft NumpadParenRight NumpadStar NumpadSubtract Escape Fn",
    "FnLock PrintScreen ScrollLock Pause BrowserBack BrowserFavorites BrowserForward",
    "BrowserHome BrowserRefresh BrowserSearch BrowserStop Eject LaunchApp1 LaunchApp2",
    "LaunchMail MediaPlayPause MediaSelect MediaStop MediaTrackNext MediaTrackPrevious",
    "Power Sleep AudioVolumeDown AudioVolumeMute AudioVolumeUp WakeUp Hyper Turbo Abort",
    "Resume Suspend Again Copy Cut Find Open Paste Props Select Undo Hiragana Katakana",
    "Unidentified F1 F2 F3 F4 F5 F6 F7 F8 F9 F10 F11 F12 F13 F14 F15 F16 F17 F18 F19 F20",
    "F21 F22 F23 F24 F25 F26 F27 F28 F29 F30 F31 F32 F33 F34 F35 BrightnessDown",
    "BrightnessUp DisplayToggleIntExt KeyboardLayoutSelect LaunchAssistant",
    "LaunchControlPanel LaunchScreenSaver MailForward MailReply MailSend MediaFastForward",
    "MediaPause MediaPlay MediaRecord MediaRewind MicrophoneMuteToggle PrivacyScreenToggle",
    "KeyboardBacklightToggle SelectTask ShowAllWindows ZoomToggle",
);

/// A modifier-plus-one-key combo, ready to be registered as a hotkey or shown
/// to the user. Field order is also the order [`KeyCombo::spec`] writes them in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyCombo {
    pub ctrl: bool,
    /// Alt on Windows, Option on macOS.
    pub alt: bool,
    pub shift: bool,
    /// The Windows key, or Command on macOS.
    pub meta: bool,
    /// The main key, in the canonical W3C form found in [`KEYS`].
    pub key: String,
}

impl KeyCombo {
    /// Read the config's syntax: `MODIFIER+...+KEY`, case-insensitive, the last
    /// token the key and everything before it modifiers. The order the modifiers
    /// are written in does not matter; `spec()` always writes them in one.
    ///
    /// Only the four real modifiers are accepted: `global-hotkey` also knows
    /// `commandorcontrol`, which means Cmd on macOS and Ctrl elsewhere, and a
    /// combo that lands on a different key per platform is not something this
    /// app can show a picture of.
    ///
    /// The error is a sentence for a settings window: it names the token that
    /// was rejected, because that is the one the user has to fix.
    pub fn parse(spec: &str) -> Result<KeyCombo, String> {
        if spec.trim().is_empty() {
            return Err(NO_COMBO.into());
        }
        // The last token is the key and everything before it is modifiers; with
        // no '+' at all the whole spec is a bare key with no modifiers.
        let (modifiers, key_token) = spec.rsplit_once('+').unwrap_or(("", spec));
        let key_token = key_token.trim();
        let key = canonical_key(key_token).ok_or_else(|| {
            format!("\"{key_token}\" is not a key name: KeyA..KeyZ, Digit0..Digit9, F1..F24, ...")
        })?;

        let mut combo = KeyCombo {
            ctrl: false,
            alt: false,
            shift: false,
            meta: false,
            key: key.to_string(),
        };
        // A bare key leaves `modifiers` empty, and `"".split('+')` yields one
        // empty token, so the loop has to be skipped rather than run once.
        if !modifiers.is_empty() {
            for token in modifiers.split('+') {
                let token = token.trim();
                // A word that is neither modifier nor key is a typo, so it is
                // reported as such rather than quietly dropping a modifier the
                // user meant to press.
                match token.to_ascii_lowercase().as_str() {
                    "ctrl" | "control" => combo.ctrl = true,
                    "alt" | "option" => combo.alt = true,
                    "shift" => combo.shift = true,
                    "super" | "meta" | "cmd" | "command" => combo.meta = true,
                    other => {
                        return Err(format!(
                            "\"{other}\" is not a modifier: ctrl, alt, shift, super"
                        ));
                    }
                }
            }
        }
        Ok(combo)
    }

    /// The config file's form, and the string `HotKey::from_str` parses:
    /// `ctrl+alt+shift+KeyM`.
    pub fn spec(&self) -> String {
        let mut spec = String::new();
        for (set, name) in [
            (self.ctrl, "ctrl"),
            (self.alt, "alt"),
            (self.shift, "shift"),
            (self.meta, "meta"),
        ] {
            if set {
                spec.push_str(name);
                spec.push('+');
            }
        }
        spec.push_str(&self.key);
        spec
    }

    /// What a settings window shows for this combo: `Ctrl+Alt+Shift+M` on
    /// Windows, `⌃⌥⇧M` on macOS. The order is Apple's own (control, option,
    /// shift, command) and matches the order `spec()` writes.
    pub fn display(&self) -> String {
        let mac = cfg!(target_os = "macos");
        let mut parts: Vec<&str> = Vec::new();
        if self.ctrl {
            parts.push(if mac { "⌃" } else { "Ctrl" });
        }
        if self.alt {
            parts.push(if mac { "⌥" } else { "Alt" });
        }
        if self.shift {
            parts.push(if mac { "⇧" } else { "Shift" });
        }
        if self.meta {
            parts.push(if mac { "⌘" } else { "Win" });
        }
        parts.push(key_label(&self.key));
        // Glyphs sit tight against the key; names need their separators back.
        parts.join(if mac { "" } else { "+" })
    }
}

/// What `parse` answers when there is nothing to parse at all.
const NO_COMBO: &str = "no key combo: use modifiers and a key, e.g. ctrl+alt+shift+KeyM";

/// `tok` as its canonical name from [`KEYS`], or `None` when nothing matches.
///
/// A lone letter or digit is shorthand for `KeyM` / `Digit3`, the same latitude
/// `global-hotkey` gives its own parser, so `ctrl+alt+m` in the config still
/// means what the user wrote.
fn canonical_key(tok: &str) -> Option<&'static str> {
    let long;
    let name = match tok.as_bytes() {
        // Printed through `char::from`: a `u8` would show its numeric value and
        // build "Key77" instead of "KeyM".
        [c] if c.is_ascii_alphabetic() => {
            long = format!("Key{}", char::from(c.to_ascii_uppercase()));
            long.as_str()
        }
        [c] if c.is_ascii_digit() => {
            long = format!("Digit{}", char::from(*c));
            long.as_str()
        }
        _ => tok,
    };
    // A linear scan of 215 short names, once per key press in the capture
    // field: too rare and too small to warrant building a map for it.
    KEYS.split(' ')
        .find(|known| known.eq_ignore_ascii_case(name))
}

/// The key on its own: `KeyM` → `M`, `Digit3` → `3`, everything else keeps its
/// W3C name (`Space`, `F5`, `PageUp`) because there is no better glyph for it.
fn key_label(key: &str) -> &str {
    let short = key.strip_prefix("Key").or(key.strip_prefix("Digit"));
    match short {
        Some(rest) if rest.chars().count() == 1 => rest,
        _ => key,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_the_config_syntax() {
        let c = KeyCombo::parse("ctrl+alt+shift+KeyM").unwrap();
        assert_eq!(c.spec(), "ctrl+alt+shift+KeyM");
        assert!(c.ctrl && c.alt && c.shift && !c.meta);
    }

    #[test]
    fn rejects_an_empty_or_keyless_combo() {
        assert!(KeyCombo::parse("").is_err());
        assert!(KeyCombo::parse("ctrl+alt").is_err());
        assert!(KeyCombo::parse("ctrl+nosuchkey").is_err());
    }

    /// The two paths the config syntax allows and a first implementation gets
    /// wrong: a combo with no modifier at all, and the shorthand spellings
    /// `global-hotkey` accepts.
    #[test]
    fn canonicalises_shorthand_and_a_bare_key() {
        assert_eq!(KeyCombo::parse("f13").unwrap().spec(), "F13");
        assert_eq!(
            KeyCombo::parse("ctrl+alt+m").unwrap().spec(),
            "ctrl+alt+KeyM"
        );
        assert_eq!(KeyCombo::parse("CTRL+1").unwrap().spec(), "ctrl+Digit1");
        assert_eq!(KeyCombo::parse("super+f5").unwrap().spec(), "meta+F5");
        assert_eq!(
            KeyCombo::parse("shift+super+alt+ctrl+KeyM").unwrap().spec(),
            "ctrl+alt+shift+meta+KeyM"
        );
        assert!(KeyCombo::parse("ctrl++KeyM").is_err());
        assert!(KeyCombo::parse("ctrl+commandorcontrol+KeyM").is_err());
    }
}
