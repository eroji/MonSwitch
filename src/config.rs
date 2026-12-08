//! The `monswitch.toml` schema and the template `monswitch config` writes.
//!
//! The CLI and both native UIs load and save through here: one schema, one
//! on-disk key order, one atomic write path.

use serde::Deserialize;
use std::{fs, path::PathBuf};

const TEMPLATE: &str = r#"# monswitch config
#
# Key combo that switches the monitor away from THIS computer.
# Modifiers: ctrl, alt (option on Mac), shift, super (Win / Cmd).
# Keys use W3C names: KeyA..KeyZ, Digit0..Digit9, F1..F24, Backquote, ...
hotkey = "ctrl+alt+shift+KeyM"

# Input Select (VCP 0x60) value of the OTHER computer's input.
# Find it with `monswitch list` while the other computer is on screen,
# or use the number you already tested in ControlMyMonitor.
target_input = 0x00

# Substring matched against the monitor's name/ID. If nothing matches and
# only one DDC-capable monitor is found, that monitor is used.
monitor = "PG32UCWM"

# Wait this long after the hotkey is released before switching, so the
# keys are fully up before the keyboard moves to the other computer.
delay_ms = 150

# Optional extra VCP writes sent BEFORE the input change, e.g. a vendor code
# that moves the monitor's USB/KVM upstream if it doesn't follow the input.
# [[pre_writes]]
# code = 0xE7
# value = 0x01
"#;

/// The commented default config file: what the CLI writes on a first run, and
/// what a UI's "reset" should go back to.
pub fn template() -> &'static str {
    TEMPLATE
}

/// Everything monswitch needs: what to press, what to write to the monitor.
#[derive(Deserialize, Debug, Clone, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Hotkey in `global_hotkey`'s W3C form, e.g. `ctrl+alt+shift+KeyM`.
    pub hotkey: String,
    /// Input Select (VCP 0x60) value of the OTHER computer's input.
    pub target_input: u16,
    /// Substring matched against the monitor's name/ID; `None` = the only one.
    #[serde(default)]
    pub monitor: Option<String>,
    /// Grace period after the hotkey is released, before the keyboard moves.
    #[serde(default = "default_delay")]
    pub delay_ms: u64,
    /// Extra VCP writes sent before the input change, e.g. a vendor code that
    /// moves the monitor's USB/KVM upstream.
    #[serde(default)]
    pub pre_writes: Vec<VcpWrite>,
}

/// One VCP write: register `code`, 16-bit `value`.
#[derive(Deserialize, Debug, Clone, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct VcpWrite {
    pub code: u8,
    pub value: u16,
}

/// The delay the shipped template asks for.
fn default_delay() -> u64 {
    150
}

impl Default for Config {
    /// The template's own values (the comments there explain each one), so a
    /// "reset" in a UI lands on exactly what the CLI would have written.
    /// `target_input` is 0, i.e. deliberately not usable until it is set.
    fn default() -> Self {
        Config {
            hotkey: "ctrl+alt+shift+KeyM".into(),
            target_input: 0,
            monitor: Some("PG32UCWM".into()),
            delay_ms: default_delay(),
            pre_writes: Vec::new(),
        }
    }
}

/// What happened when the config was read, with the path that was tried.
#[derive(Debug, PartialEq)]
pub enum LoadStatus {
    /// File present and matching the schema.
    Ok(Config),
    /// Nothing at that path. Creating the template is the caller's choice: the
    /// CLI writes it, a UI offers to.
    Missing(PathBuf),
    /// File present but rejected. The `String` is the serde message verbatim,
    /// which names the unknown or mistyped key; the UI shows it as-is.
    Invalid(PathBuf, String),
}

/// Read the config without writing anything, telling "absent" apart from
/// "broken".
pub fn load_status() -> LoadStatus {
    let path = config_path();
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return LoadStatus::Missing(path),
        // Unreadable (permissions, a directory in the way) is as unusable as
        // bad TOML; the OS message says which it was.
        Err(e) => return LoadStatus::Invalid(path, e.to_string()),
    };
    match toml::from_str::<Config>(&text) {
        Ok(cfg) => LoadStatus::Ok(cfg),
        Err(e) => LoadStatus::Invalid(path, e.to_string()),
    }
}

/// Where per-user config lives: `<platform config dir>/monswitch`.
pub fn config_dir() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("monswitch")
}

/// Full path of the config file. `MONSWITCH_CONFIG` overrides it wholesale,
/// which is also how the tests redirect it.
pub fn config_path() -> PathBuf {
    std::env::var_os("MONSWITCH_CONFIG")
        .map(PathBuf::from)
        .unwrap_or_else(|| config_dir().join("config.toml"))
}

/// Write `cfg` to [`config_path`], atomically: an interrupted save leaves the
/// previous file alone instead of a half-written one nothing can load.
pub fn save(cfg: &Config) -> std::io::Result<()> {
    let path = config_path();
    // The temp file has to share the target's directory: rename() is only
    // atomic, and only allowed at all, within one filesystem.
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let mut tmp = path.clone().into_os_string();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);

    fs::write(&tmp, toml_text(cfg))?;
    // Replaces an existing file on both Unix and Windows.
    fs::rename(&tmp, &path)?;
    Ok(())
}

/// Render `cfg` as TOML. Hand-written rather than derived so the key order
/// matches [`template`] and `pre_writes` stays an array-of-tables: the compact
/// `0xE7=0x01` form is a UI field, not the file format.
fn toml_text(cfg: &Config) -> String {
    let mut out = String::new();
    out.push_str(&format!("hotkey = {}\n", quoted(&cfg.hotkey)));
    out.push_str(&format!("target_input = 0x{:02X}\n", cfg.target_input));
    // Left out entirely when unset; the schema defaults it to `None`.
    if let Some(monitor) = &cfg.monitor {
        out.push_str(&format!("monitor = {}\n", quoted(monitor)));
    }
    out.push_str(&format!("delay_ms = {}\n", cfg.delay_ms));
    for w in &cfg.pre_writes {
        out.push_str(&format!(
            "\n[[pre_writes]]\ncode = 0x{:02X}\nvalue = 0x{:02X}\n",
            w.code, w.value
        ));
    }
    out
}

/// `s` as a TOML basic string, escaped by the toml crate rather than by hand.
fn quoted(s: &str) -> String {
    toml::Value::String(s.to_owned()).to_string()
}

/// The UI's compact form, `0xE7=0x01, 0xE8=2`, back into VCP writes. Blank
/// fields are skipped, so a trailing comma is not an error.
pub fn parse_pre_writes(s: &str) -> Result<Vec<VcpWrite>, String> {
    let mut out = Vec::new();
    for field in s.split(',') {
        let field = field.trim();
        if field.is_empty() {
            continue;
        }
        let (code, value) = field
            .split_once('=')
            .ok_or_else(|| format!("{field}: expected CODE=VALUE, e.g. 0xE7=0x01"))?;
        out.push(VcpWrite {
            code: number(code)
                .and_then(|v| u8::try_from(v).ok())
                .ok_or_else(|| format!("{}: code must be 0x00..=0xFF", code.trim()))?,
            value: number(value)
                .and_then(|v| u16::try_from(v).ok())
                .ok_or_else(|| format!("{}: value must be 0x0000..=0xFFFF", value.trim()))?,
        });
    }
    Ok(out)
}

/// `0x`-prefixed hex or plain decimal; `None` when neither fits in a `u32`.
fn number(s: &str) -> Option<u32> {
    let s = s.trim();
    match s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        Some(hex) => u32::from_str_radix(hex, 16).ok(),
        None => s.parse().ok(),
    }
}

/// VCP writes as the UI's compact form: `0xE7=0x01, 0xE8=0x02`.
pub fn format_pre_writes(w: &[VcpWrite]) -> String {
    w.iter()
        .map(|w| format!("0x{:02X}=0x{:02X}", w.code, w.value))
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        sync::{Mutex, OnceLock},
    };

    /// Every test here points `MONSWITCH_CONFIG` at its own temp dir, and
    /// edition 2024 made `set_var` unsafe because another thread may be reading
    /// the environment. One lock, held for the whole test, covers both.
    fn env_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn set_config_path(path: &std::path::Path) {
        // SAFETY: no other test reads the environment without `env_lock()`.
        unsafe { std::env::set_var("MONSWITCH_CONFIG", path) };
    }

    #[test]
    fn missing_config_is_reported_as_missing() {
        let _guard = env_lock();
        let dir = tempfile::tempdir().unwrap();
        set_config_path(&dir.path().join("nope.toml"));
        assert!(matches!(load_status(), LoadStatus::Missing(_)));
    }

    #[test]
    fn unknown_key_is_invalid_with_the_key_named() {
        let _guard = env_lock();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        set_config_path(&path);
        // Fixture: the shipped template plus a key nothing in the schema knows.
        fs::write(&path, format!("{}\nbogus = 1\n", template())).unwrap();
        match load_status() {
            LoadStatus::Invalid(at, msg) => {
                assert_eq!(at, path);
                assert!(
                    msg.contains("bogus"),
                    "message does not name the key: {msg}"
                );
            }
            other => panic!("expected Invalid, got {other:?}"),
        }
    }

    #[test]
    fn save_round_trips_every_field_and_keeps_section_order() {
        let _guard = env_lock();
        let dir = tempfile::tempdir().unwrap();
        set_config_path(&dir.path().join("config.toml"));
        let cfg = Config {
            hotkey: "ctrl+alt+KeyM".into(),
            target_input: 0x1A,
            monitor: Some("PG32".into()),
            delay_ms: 250,
            pre_writes: vec![VcpWrite {
                code: 0xE7,
                value: 1,
            }],
        };
        save(&cfg).unwrap();

        let text = fs::read_to_string(config_path()).unwrap();
        let at: Vec<usize> = ["hotkey", "target_input", "monitor", "delay_ms"]
            .iter()
            .map(|key| {
                text.find(key)
                    .unwrap_or_else(|| panic!("no {key} in:\n{text}"))
            })
            .collect();
        assert!(
            at.windows(2).all(|pair| pair[0] < pair[1]),
            "keys not in template order in:\n{text}"
        );
        assert_eq!(load_status(), LoadStatus::Ok(cfg));
    }

    #[test]
    fn save_is_atomic_when_the_target_is_replaced() {
        let _guard = env_lock();
        let dir = tempfile::tempdir().unwrap();
        set_config_path(&dir.path().join("config.toml"));
        save(&Config {
            target_input: 1,
            ..Default::default()
        })
        .unwrap();
        save(&Config {
            target_input: 0x10,
            ..Default::default()
        })
        .unwrap();

        let leftovers: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "temp files left behind: {leftovers:?}"
        );
        assert_eq!(
            load_status(),
            LoadStatus::Ok(Config {
                target_input: 0x10,
                ..Default::default()
            })
        );
    }

    #[test]
    fn pre_writes_compact_form_round_trips() {
        assert_eq!(
            format_pre_writes(&parse_pre_writes("0xE7=0x01, 0xE8=2").unwrap()),
            "0xE7=0x01, 0xE8=0x02"
        );
        assert_eq!(parse_pre_writes("").unwrap(), vec![]);
        assert!(parse_pre_writes("0xE7").is_err());
        assert!(parse_pre_writes("0x1FF=0x01").is_err());
    }
}
