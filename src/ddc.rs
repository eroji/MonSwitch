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
/// panel the config names or, when nothing is named, whichever one answers. The
/// WinAPI backend gives every panel on a Windows desk the same name, so what tells
/// them apart is the `model(...)` each one publishes in its own capability string -
/// and a desk of panels that publish none has this entry as its only honest choice.
pub const AUTO_LABEL: &str = "auto (DDC monitor)";

/// One monitor a settings window can offer in its combo box.
#[derive(Debug, Clone)]
pub struct DisplayEntry {
    /// What the user reads: the panel's own model name and the DDC id.
    pub label: String,
    /// The value to store in `monitor`: the shortest part of the panel's names no
    /// other panel answers to, or the id when the names can. `None` when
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

/// What a panel says about itself in the capability string it sends back.
///
/// Both fields come out of one read, see [`read_panel`]. The name is the reason
/// this exists: the WinAPI backend reads no EDID, so `Display::info` has nothing to
/// say about a Windows panel and `model(...)` is the only place `PG32UCWM` appears.
#[derive(Debug, Default)]
pub struct Panel {
    /// The `model(...)` field, when the string has a non-empty one.
    pub model: Option<String>,
    /// The values `60(...)` declares, sorted and deduped. Empty when it declares
    /// none.
    pub values: Vec<u8>,
}

/// Read one panel's capability string and take both answers from it.
///
/// One read, not two: a probe that wants the name and the input list asks each
/// candidate panel once, and every DDC transaction on a panel that has gone to
/// sleep costs its full timeout. `None` is that panel's answer, not a failed
/// request - a panel that will not talk is a normal thing to find on a desk - so
/// the caller falls back to probing and the log says what could not be read.
///
/// Takes `&mut` because every DDC read does, and is deliberately free of any
/// choice about *which* panel to ask: that is [`find_monitor`]'s job.
pub fn read_panel(display: &mut Display) -> Option<Panel> {
    let string = match display.handle.capabilities_string() {
        Ok(string) => string,
        Err(e) => {
            log(&format!(
                "capabilities read failed on {}: {e}",
                display.info.id
            ));
            return None;
        }
    };
    Some(Panel {
        model: caps::model_name(&string),
        values: caps::parse_input_values(&string),
    })
}

/// The capability string's name for a panel that was read, as `describe` and the
/// combo label want it: `None` covers both "not read" and "no `model(...)`".
fn caps_model(panel: Option<&Panel>) -> Option<&str> {
    panel.and_then(|read| read.model.as_deref())
}

/// The line `monswitch list` prints per monitor, and the tail of the "several
/// monitors found" error.
///
/// `caps_model` comes from [`read_panel`] and is passed in rather than read here
/// because this is a formatting function: it runs over a whole list of panels, and
/// a DDC transaction hidden in each line would be slow and would fail silently.
/// It is the only name a Windows panel has, so it goes on the line even though the
/// backend's own `model` field is there too - one says `?`, the other says what is
/// plugged in.
pub fn describe(d: &Display, caps_model: Option<&str>) -> String {
    let i = &d.info;
    let named = match caps_model {
        Some(model) => format!(" | caps model: {model}"),
        None => String::new(),
    };
    format!(
        "{} | id: {} | mfr: {} | model: {}{named}",
        i.backend,
        i.id,
        i.manufacturer_id.as_deref().unwrap_or("?"),
        i.model_name.as_deref().unwrap_or("?"),
    )
}

/// Every string of the panel that a `monitor =` pattern is matched against,
/// lowercased: what `find_monitor` searches and what a pattern has to be unique
/// against are the same fields.
///
/// `panel` is the capability read, when the caller has one. Its `model(...)` has to
/// be in this list for two reasons: it is the field that names a Windows panel at
/// all, and a pattern saved from it has to match again on the next run.
fn haystacks(d: &Display, panel: Option<&Panel>) -> Vec<String> {
    let i = &d.info;
    [
        Some(i.id.as_str()),
        i.model_name.as_deref(),
        i.manufacturer_id.as_deref(),
        caps_model(panel),
    ]
    .into_iter()
    .flatten()
    .map(|s| s.to_lowercase())
    .collect()
}

/// Pick the monitor to talk to, in this order:
///
/// 1. a pattern matching one of the panel's names, the name in its capability
///    string included;
/// 2. the only panel on the desk;
/// 3. the first panel whose capability string declares an input list;
/// 4. the first panel that answers a VCP 0x60 read;
/// 5. an error listing them all.
///
/// Steps 3 and 4 are what makes this work on a Windows desk where nothing is
/// named. The WinAPI backend reads no EDID, so every panel enumerates as "Generic
/// PnP Monitor" with no model and a name the user typed or read off the OSD
/// (`monitor = "PG32UCWM"`) matches none of the fields `ddc-hi` fills in - which is
/// why step 1 also reads the capability string: the panel publishes its name there
/// itself, and that read is what tells the two apart. Step 3 exists because two
/// identical-looking panels are normal on Windows and the ASUS answers a read just
/// like the LG does while only one of them is on the desk: a panel that goes to the
/// trouble of listing its inputs is one this app is for, which is a stronger claim
/// than not timing out on one VCP code. The cost is one capability read per
/// candidate, on a caller's worker thread; a panel that has stopped answering costs
/// its usual timeout and then loses.
///
/// The returned [`Panel`] is what the chosen panel's capability string said, or an
/// empty one when it was picked without reading (steps 1 and 2), so a caller that
/// wants the name or the input list asks with [`read_panel`] and pays for the one
/// transaction that the choice did not need.
pub fn find_monitor(pattern: Option<&str>) -> Result<(Display, Panel)> {
    let mut displays = Display::enumerate();
    if displays.is_empty() {
        bail!("no DDC/CI-capable monitors found (is DDC/CI enabled in the monitor's OSD?)");
    }
    let needle = pattern.map(|p| p.to_lowercase());

    // The part of step 1 that is free: everything the backend knows without asking
    // the panel, which is all of it on macOS and none of it on Windows.
    if let Some(name) = &needle
        && let Some(idx) = displays
            .iter()
            .position(|d| haystacks(d, None).iter().any(|s| s.contains(name.as_str())))
    {
        return Ok((displays.swap_remove(idx), Panel::default()));
    }

    // Step 2, before the rest of step 1: with one panel there is nothing to choose,
    // so reading its capability string to check a name could only end up returning
    // the same panel a DDC transaction later.
    if displays.len() == 1 {
        return Ok((displays.remove(0), Panel::default()));
    }

    // Past here the panels have to be asked. One capability read each, kept for
    // every question below (its name, its input list, and the listing in step 5)
    // rather than read once per question: each read is a DDC transaction, and twice
    // as many of them is twice the wait on a desk where a panel is asleep.
    let mut panels: Vec<Option<Panel>> = displays.iter_mut().map(read_panel).collect();

    // The rest of step 1: the name the panel publishes in its own capability
    // string. On the desk this was built for, this is the step that picks the ASUS
    // over the LG.
    if let Some(name) = &needle
        && let Some(idx) = panels.iter().position(|panel| {
            caps_model(panel.as_ref()).is_some_and(|m| m.to_lowercase().contains(name.as_str()))
        })
    {
        return Ok((
            displays.swap_remove(idx),
            panels.swap_remove(idx).unwrap_or_default(),
        ));
    }

    // Step 3, then step 4. The VCP read is only tried when no panel declared its
    // inputs, because it distinguishes nothing that step 3 already settled and a
    // dead panel answers it only after its timeout.
    let mut chosen = panels
        .iter()
        .position(|panel| panel.as_ref().is_some_and(|read| !read.values.is_empty()));
    if chosen.is_none() {
        chosen = displays
            .iter_mut()
            .position(|d| d.handle.get_vcp_feature(INPUT_SELECT).is_ok());
    }
    if let Some(idx) = chosen {
        return Ok((
            displays.swap_remove(idx),
            panels.swap_remove(idx).unwrap_or_default(),
        ));
    }

    // Probing means asking each panel in turn, so the failure listing has to be
    // taken after the reads that produced these names, from what is left.
    let list: Vec<String> = displays
        .iter()
        .zip(&panels)
        .map(|(d, panel)| describe(d, caps_model(panel.as_ref())))
        .collect();
    Err(anyhow!(
        "several monitors found, none matched {needle:?}, none declared an input list and none answered input select:\n  {}",
        list.join("\n  ")
    ))
}

/// Every connected monitor, for a combo box.
///
/// Reads every panel's capability string, which is where the only name a Windows
/// panel has is written. That is a DDC transaction per panel, so both settings
/// windows run this on a worker thread rather than in the window procedure.
pub fn list_displays() -> Result<Vec<DisplayEntry>> {
    let mut displays = Display::enumerate();
    if displays.is_empty() {
        bail!("no DDC/CI-capable monitors found (is DDC/CI enabled in the monitor's OSD?)");
    }
    let panels: Vec<Option<Panel>> = displays.iter_mut().map(read_panel).collect();
    let mut entries: Vec<DisplayEntry> = displays
        .iter()
        .zip(&panels)
        .enumerate()
        .map(|(n, (d, panel))| DisplayEntry {
            label: base_label(d, caps_model(panel.as_ref())),
            pattern: unique_pattern(n, &displays, &panels),
        })
        .collect();

    // Number the labels that repeat: two identical "Generic PnP Monitor" lines in
    // a combo box cannot be picked from, and the position in the list is the only
    // thing that tells those two panels apart. Panels that name themselves in their
    // capability string never get here; panels that do not are exactly as
    // indistinguishable as they ever were. It is display text only - what the UI
    // saves for them is `pattern`, which is `None` in exactly this case.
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
///
/// `caps_model` wins over the backend's field: on Windows the backend has none, so
/// preferring the name the panel publishes is what turns two "Generic PnP Monitor"
/// lines into `PG32UCWM` and whatever the LG calls itself.
fn base_label(d: &Display, caps_model: Option<&str>) -> String {
    match caps_model.or(d.info.model_name.as_deref()) {
        Some(model) => format!("{model} ({})", d.info.id),
        None => d.info.id.clone(),
    }
}

/// The shortest substring of this monitor's names that no other monitor matches,
/// so the saved `monitor =` stays short but still points at the right panel when a
/// second one appears; the id when there are no names.
///
/// The capability string's `model(...)` is the first name tried and the best one:
/// on Windows it is the only one, and [`find_monitor`] re-matches against that same
/// field, so a pattern saved from it needs no EDID and no SetupAPI to hold.
///
/// `None` when every substring of every name and the id itself appear in another
/// monitor too - identical panels, which is the normal answer on Windows when the
/// panels do not name themselves, where the WinAPI backend gives no EDID and every
/// monitor is "Generic PnP Monitor". Saving a pattern that matches both panels
/// would be saving a coin toss, so the UI stores nothing and [`find_monitor`]
/// probes instead.
fn unique_pattern(
    monitor: usize,
    displays: &[Display],
    panels: &[Option<Panel>],
) -> Option<String> {
    let others: Vec<String> = displays
        .iter()
        .zip(panels)
        .enumerate()
        .filter(|(n, _)| *n != monitor)
        .flat_map(|(_, (d, panel))| haystacks(d, panel.as_ref()))
        .collect();

    // Best name first: the panel's own, then whatever the backend read for it.
    let names = [
        caps_model(panels[monitor].as_ref()).map(str::to_string),
        displays[monitor].info.model_name.clone(),
    ];

    if others.is_empty() {
        // One panel on the desk, so any name is unique and the whole of the best one
        // reads better in a config file than its shortest prefix.
        return names
            .into_iter()
            .flatten()
            .next()
            .or_else(|| Some(displays[monitor].info.id.clone()));
    }

    for name in names.into_iter().flatten() {
        if let Some(needle) = shortest_unique(&name, &others) {
            return Some(needle);
        }
    }

    // Nothing the names offer is unique; the id is the last word, and when another
    // panel shares it too there is no pattern left to save.
    let id = displays[monitor].info.id.clone();
    if others.iter().any(|h| h.contains(&id.to_lowercase())) {
        None
    } else {
        Some(id)
    }
}

/// The shortest substring of `name` that appears in none of `others`, which are
/// already lowercased. Shortest first, then leftmost.
///
/// Walked in `char`s rather than bytes: names come off the wire and a non-ASCII one
/// must not panic on a slice.
fn shortest_unique(name: &str, others: &[String]) -> Option<String> {
    let chars: Vec<char> = name.chars().collect();
    for len in 1..=chars.len() {
        for start in 0..=chars.len() - len {
            let needle: String = chars[start..start + len].iter().collect();
            if others.iter().any(|h| h.contains(&needle.to_lowercase())) {
                continue;
            }
            return Some(needle);
        }
    }
    None
}

/// Read the current input and the declared input list from one monitor.
///
/// Both reads are soft. A panel with no Input Select, or one whose capability
/// string the transport truncates, is a normal monitor, not a failed request:
/// `values` stays empty, which sends the UI to its own fallback list, `current`
/// becomes `None`, which the UI shows as unknown rather than a guessed value,
/// and the log says what could not be read.
pub fn read_targets(monitor: Option<&str>) -> Result<Targets> {
    let (mut mon, panel) = find_monitor(monitor)?;

    let current = match mon.handle.get_vcp_feature(INPUT_SELECT) {
        Ok(v) => Some(v.value()),
        Err(e) => {
            log(&format!("input select read failed on {}: {e}", mon.info.id));
            None
        }
    };

    // Picking the panel usually meant reading this string already, so its input
    // list is used rather than asking the same panel twice. Empty means either that
    // the string declares nothing (a real answer, and the fallback below reads it
    // again to find out nothing new) or that the panel was chosen without a read at
    // all - matched by name, or the only one here.
    let values = if !panel.values.is_empty() {
        panel.values
    } else {
        match read_panel(&mut mon) {
            Some(read) => read.values,
            None => Vec::new(),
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
/// which that was unless the caller says so. The name from the capability string is
/// what makes that line worth reading on Windows, and it is already in hand because
/// picking the panel by probing read it.
pub fn apply(cfg: &Config) -> Result<String> {
    let (mut mon, panel) = find_monitor(cfg.monitor.as_deref())?;
    for w in &cfg.pre_writes {
        mon.handle
            .set_vcp_feature(w.code, w.value)
            .with_context(|| format!("writing VCP 0x{:02X} = 0x{:X}", w.code, w.value))?;
        thread::sleep(WRITE_GAP);
    }
    mon.handle
        .set_vcp_feature(INPUT_SELECT, cfg.target_input)
        .with_context(|| format!("setting input to 0x{:X}", cfg.target_input))?;
    Ok(describe(&mon, panel.model.as_deref()))
}
