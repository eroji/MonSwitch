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

/// One monitor a settings window can offer in its combo box.
#[derive(Debug, Clone)]
pub struct DisplayEntry {
    /// What the user reads: model name and DDC id.
    pub label: String,
    /// The value to store in `monitor`: the shortest part of the model name no
    /// other monitor answers to, or the id when the names cannot tell them apart.
    pub pattern: String,
}

/// What the UI needs to fill its input controls for one monitor.
#[derive(Debug, Default)]
pub struct Targets {
    /// VCP 0x60 as it reads right now, `None` when the monitor will not say.
    pub current: Option<u16>,
    /// The input values the capability string declares; empty when it declares
    /// none, which sends the UI to its free-form hex field.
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

/// Pick the monitor to talk to: substring match first, else the only one present.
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
    let list: Vec<String> = displays.iter().map(describe).collect();
    Err(anyhow!(
        "several monitors found and none matched {:?}:\n  {}",
        pattern,
        list.join("\n  ")
    ))
}

/// Every connected monitor, for a combo box.
pub fn list_displays() -> Result<Vec<DisplayEntry>> {
    let displays = Display::enumerate();
    if displays.is_empty() {
        bail!("no DDC/CI-capable monitors found (is DDC/CI enabled in the monitor's OSD?)");
    }
    Ok(displays
        .iter()
        .enumerate()
        .map(|(n, d)| DisplayEntry {
            label: match d.info.model_name.as_deref() {
                // The id is what tells two identical panels apart, and all a
                // monitor that reports no name has to go by.
                Some(model) => format!("{model} ({})", d.info.id),
                None => d.info.id.clone(),
            },
            pattern: unique_pattern(n, &displays),
        })
        .collect())
}

/// The shortest substring of this monitor's model name that no other monitor
/// matches, so the saved `monitor =` stays short but still points at the right
/// panel when a second one appears. Falls back to the id when the model names
/// are missing or identical; with nothing else connected the whole name is the
/// pattern, because there is nothing to be short about.
fn unique_pattern(monitor: usize, displays: &[Display]) -> String {
    let info = &displays[monitor].info;
    let Some(model) = info.model_name.as_deref() else {
        return info.id.clone();
    };
    let others: Vec<String> = displays
        .iter()
        .enumerate()
        .filter(|(n, _)| *n != monitor)
        .flat_map(|(_, d)| haystacks(d))
        .collect();
    if others.is_empty() {
        return model.to_string();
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
            return needle;
        }
    }
    // Every substring appears in another monitor too: identical panels.
    info.id.clone()
}

/// Read the current input and the declared input list from one monitor.
///
/// Both reads are soft. A panel with no Input Select, or one whose capability
/// string the transport truncates, is a normal monitor, not a failed request:
/// the UI gets an empty list plus whatever `current` it can show, and the log
/// says what could not be read.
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
pub fn apply(cfg: &Config) -> Result<()> {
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
    Ok(())
}
