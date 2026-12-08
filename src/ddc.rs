//! Talking to the monitor: what is connected, which one to use, reading and
//! writing VCP features.
//!
//! The CLI and both native UIs come through here, so `ddc-hi` is used in exactly
//! one place. Nothing in this module waits for `delay_ms`: a "Switch now" button
//! has to switch now, so the grace period belongs to the hotkey worker that
//! presses the button on the user's behalf.

use crate::log;
use anyhow::{Context, Result, anyhow, bail};
use ddc_hi::{Ddc, Display};
use monswitch::caps;
use monswitch::config::Config;
use std::{thread, time::Duration};

/// MCCS VCP code for "Input Select".
pub const INPUT_SELECT: u8 = 0x60;

/// The gap between two VCP writes. Monitors drop a command that arrives while
/// they are still processing the previous one, which is how a pre_write that
/// works on its own ends up ignored.
const WRITE_GAP: Duration = Duration::from_millis(50);

/// What the monitor combo shows for `monitor = None`: monswitch drives whichever
/// panel answers DDC. A name is a luxury the WinAPI backend does not have, so on
/// Windows this is usually the only honest entry in the list.
pub const AUTO_LABEL: &str = "auto (DDC monitor)";

/// One monitor a settings window can offer in its combo box.
#[derive(Debug, Clone)]
pub struct DisplayEntry {
    /// What the user reads: model name and DDC id.
    pub label: String,
    /// The value to store in `monitor`: the shortest part of the model name no
    /// other monitor answers to, or the id when the names can. `None` when
    /// nothing tells the panels apart, which is the same as leaving `monitor`
    /// unset and lets [`find_monitor`] pick by probing.
    pub pattern: Option<String>,
}

/// What the UI needs to fill its input controls for one monitor.
#[derive(Debug, Default)]
pub struct Targets {
    /// VCP 0x60 as it reads right now, `None` when the monitor will not say.
    pub current: Option<u16>,
    /// The input values the capability string declares. Empty when it declares
    /// none or the read failed, which sends the UI to `vesa::standard_inputs()`.
    pub values: Vec<u8>,
}

/// The line `monswitch list` prints per monitor, and the tail of the "several
/// monitors found" error.
pub fn describe(d: &Display) -> String {
    let i = &d.info;
    format!(
        "{} | id: {} | mfr: {} | model: {}",
        i.backend,
        i.id,
        i.manufacturer_id.as_deref().unwrap_or("?"),
        i.model_name.as_deref().unwrap_or("?"),
    )
}

/// Every string of the monitor that a `monitor =` pattern is matched against,
/// lowercased: what `find_monitor` searches and what a pattern has to be unique
/// against are the same fields.
fn haystacks(d: &Display) -> Vec<String> {
    let i = &d.info;
    [
        Some(&i.id),
        i.model_name.as_ref(),
        i.manufacturer_id.as_ref(),
    ]
    .into_iter()
    .flatten()
    .map(|s| s.to_lowercase())
    .collect()
}

/// Pick the monitor to talk to: substring match first, else the only one
/// present, else the first one that answers Input Select.
///
/// The probe is what makes this work on Windows. The WinAPI backend reads no
/// EDID, so every panel enumerates as "Generic PnP Monitor" with no model name,
/// and a config written on a machine where names do exist (`monitor =
/// "PG32UCWM"`) matches nothing here. A panel that answers VCP 0x60 is by
/// definition one this app can drive, so an unmatched name is only fatal when
/// nothing answers either. The cost is one extra VCP read per candidate, on a
/// caller's worker thread: a panel that has stopped answering costs its usual
/// timeout and then loses.
pub fn find_monitor(pattern: Option<&str>) -> Result<Display> {
    let mut displays = Display::enumerate();
    if displays.is_empty() {
        bail!("no DDC/CI-capable monitors found (is DDC/CI enabled in the monitor's OSD?)");
    }
    if let Some(p) = pattern.map(|p| p.to_lowercase())
        && let Some(idx) = displays
            .iter()
            .position(|d| haystacks(d).iter().any(|s| s.contains(&p)))
    {
        return Ok(displays.swap_remove(idx));
    }
    if displays.len() == 1 {
        return Ok(displays.remove(0));
    }
    // Probing means asking each panel in turn, so `describe` for the failure has
    // to be taken before the probe consumes the list.
    let list: Vec<String> = displays.iter().map(describe).collect();
    if let Some(idx) = displays
        .iter_mut()
        .position(|d| d.handle.get_vcp_feature(INPUT_SELECT).is_ok())
    {
        return Ok(displays.swap_remove(idx));
    }
    Err(anyhow!(
        "several monitors found, none matched {pattern:?} and none answered input select:\n  {}",
        list.join("\n  ")
    ))
}

/// Every connected monitor, for a combo box.
pub fn list_displays() -> Result<Vec<DisplayEntry>> {
    let displays = Display::enumerate();
    if displays.is_empty() {
        bail!("no DDC/CI-capable monitors found (is DDC/CI enabled in the monitor's OSD?)");
    }
    let mut entries: Vec<DisplayEntry> = displays
        .iter()
        .enumerate()
        .map(|(n, d)| DisplayEntry {
            label: base_label(d),
            pattern: unique_pattern(n, &displays),
        })
        .collect();

    // Number the labels that repeat: two identical "Generic PnP Monitor" lines in
    // a combo box cannot be picked from, and the position in the list is the only
    // thing that tells those two panels apart. It is display text only - what the
    // UI saves for them is `pattern`, which is `None` in exactly this case.
    let labels: Vec<&str> = entries.iter().map(|e| e.label.as_str()).collect();
    let doubled: Vec<bool> = labels
        .iter()
        .copied()
        .map(|label| {
            labels
                .iter()
                .copied()
                .filter(|other| *other == label)
                .count()
                > 1
        })
        .collect();
    for (n, entry) in entries.iter_mut().enumerate() {
        if doubled[n] {
            entry.label = format!("{} [#{n}]", entry.label);
        }
    }
    Ok(entries)
}

/// The combo line for one monitor before the index suffix: the model name and
/// the id that tells two identical panels apart, or just the id for a panel that
/// reports no name at all.
fn base_label(d: &Display) -> String {
    match d.info.model_name.as_deref() {
        Some(model) => format!("{model} ({})", d.info.id),
        None => d.info.id.clone(),
    }
}

/// The shortest substring of this monitor's model name that no other monitor
/// matches, so the saved `monitor =` stays short but still points at the right
/// panel when a second one appears; the id when the model names are missing.
///
/// `None` when every substring of the name and the id itself appear in another
/// monitor too - identical panels, which is the normal answer on Windows, where
/// the WinAPI backend gives no EDID and every monitor is "Generic PnP Monitor".
/// Saving a pattern that matches both panels would be saving a coin toss, so the
/// UI stores nothing and [`find_monitor`] probes instead.
fn unique_pattern(monitor: usize, displays: &[Display]) -> Option<String> {
    let info = &displays[monitor].info;
    let others: Vec<String> = displays
        .iter()
        .enumerate()
        .filter(|(n, _)| *n != monitor)
        .flat_map(|(_, d)| haystacks(d))
        .collect();

    if let Some(model) = info.model_name.as_deref() {
        if others.is_empty() {
            return Some(model.to_string());
        }

        // Shortest first, then leftmost. Walked in `char`s rather than bytes: the
        // name comes from EDID and a non-ASCII one must not panic on a slice.
        let name: Vec<char> = model.chars().collect();
        for len in 1..=name.len() {
            for start in 0..=name.len() - len {
                let needle: String = name[start..start + len].iter().collect();
                if others.iter().any(|h| h.contains(&needle.to_lowercase())) {
                    continue;
                }
                return Some(needle);
            }
        }
    }

    // Nothing the model name offers is unique; the id is the last word, and when
    // another panel shares it too there is no pattern left to save.
    let id = info.id.clone();
    if others.iter().any(|h| h.contains(&id.to_lowercase())) {
        None
    } else {
        Some(id)
    }
}

/// Read the current input and the declared input list from one monitor.
///
/// Both reads are soft. A panel with no Input Select, or one whose capability
/// string the transport truncates, is a normal monitor, not a failed request:
/// `values` stays empty, which sends the UI to its own fallback list, `current`
/// becomes `None`, which the UI shows as unknown rather than a guessed value,
/// and the log says what could not be read.
pub fn read_targets(monitor: Option<&str>) -> Result<Targets> {
    let mut mon = find_monitor(monitor)?;

    let current = match mon.handle.get_vcp_feature(INPUT_SELECT) {
        Ok(v) => Some(v.value()),
        Err(e) => {
            log(&format!("input select read failed on {}: {e}", mon.info.id));
            None
        }
    };

    let values = match mon.handle.capabilities_string() {
        Ok(string) => caps::parse_input_values(&string),
        Err(e) => {
            log(&format!("capabilities read failed on {}: {e}", mon.info.id));
            Vec::new()
        }
    };

    Ok(Targets { current, values })
}

/// Write what the config asks for: the pre-writes in order, then Input Select.
///
/// Assumes the caller already waited `delay_ms` if it wanted to.
///
/// The `Ok` value is [`describe`] of the panel the write landed on, and callers
/// put it in their log line. On a desk with two identical panels that is the only
/// way to tell, after the fact, whether the hotkey moved the screen in front of
/// the user or the phantom twin next to it: `find_monitor` answers whichever one
/// the config names or probes first, and a successful write says nothing about
/// which that was unless the caller says so.
pub fn apply(cfg: &Config) -> Result<String> {
    let mut mon = find_monitor(cfg.monitor.as_deref())?;
    for w in &cfg.pre_writes {
        mon.handle
            .set_vcp_feature(w.code, w.value)
            .with_context(|| format!("writing VCP 0x{:02X} = 0x{:X}", w.code, w.value))?;
        thread::sleep(WRITE_GAP);
    }
    mon.handle
        .set_vcp_feature(INPUT_SELECT, cfg.target_input)
        .with_context(|| format!("setting input to 0x{:X}", cfg.target_input))?;
    Ok(describe(&mon))
}
