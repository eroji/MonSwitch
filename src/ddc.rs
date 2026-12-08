//! Talking to the monitor: what is connected, which one to use, reading and
//! writing VCP features.
//!
//! The CLI and both native UIs come through here, so `ddc-hi` is used in exactly
//! one place. Nothing in this module waits for `delay_ms`: a "Switch now" button
//! has to switch now, so the grace period belongs to the hotkey worker that
//! presses the button on the user's behalf.
//!
//! One thread talks to a panel at a time, process-wide: every entry point that
//! touches hardware runs inside [`with_ddc`], because the desk read an app starts
//! at launch and the write a hotkey press makes are two different threads asking
//! one panel questions, and a panel asked two interleaved questions answers
//! neither with nothing.

use crate::log;
use anyhow::{Context, Result, anyhow, bail};
use ddc_hi::{Ddc, Display};
use monswitch::caps;
use monswitch::config::{self, Config};
use std::{
    sync::Mutex,
    thread,
    time::{Duration, Instant},
};

/// MCCS VCP code for "Input Select".
pub const INPUT_SELECT: u8 = 0x60;

/// The gap between two VCP writes. Monitors drop a command that arrives while
/// they are still processing the previous one, which is how a pre_write that
/// works on its own ends up ignored.
const WRITE_GAP: Duration = Duration::from_millis(50);

/// One lock for every DDC/CI transaction in this process. See [`with_ddc`].
static DDC: Mutex<()> = Mutex::new(());

/// Run `f` with the process-wide hardware lock held, so only one thing at a
/// time is ever talking to a panel.
///
/// The evidence this is for: the same panel that answers `monswitch caps` with
/// its full string on the third attempt answered the settings window with
/// nothing at all - no input list, and no current input either, which is a
/// single register read the CLI gets right every time. The difference between
/// the two paths is not the panel, it is what the process was doing at the
/// time: the window used to fire two jobs the moment it opened (one for the
/// popup, one for the input fields), each one enumerating the desk and then
/// reading the *same* panel's capability string on its own thread, while the
/// CLI does exactly one thing and then exits. Two interleaved transactions on
/// one `IOAVService` is how a reply comes back short or checksummed wrong, and
/// a handle that was half-way through a 1.1 kB read when someone else started
/// their own is not a handle the second reader can trust either.
///
/// One sweep per start ([`read_desk`]) removes the window's second read of every
/// panel, and it does not remove the need for this lock: what is left is the
/// sweep the app runs at launch on its own thread and the write a hotkey press
/// makes on another, which is the same two threads asking one panel questions at
/// once. The desk read and the press still line up behind each other here.
///
/// So hardware access is serialised here rather than in the callers, where it
/// would have to be remembered twice (both settings windows) and got wrong
/// once. The public entries that touch a panel take it: [`read_desk`],
/// [`list_displays`], [`read_targets`], [`resolve`], [`apply`],
/// [`apply_resolved`] and [`caps_report`]; `main.rs`'s `set` command wraps
/// itself. What stays unlocked is everything those call internally -
/// [`find_monitor`], [`choose`], [`decide`], [`read_panel`], [`write`] -
/// because the lock is not reentrant and
/// [`probe_panels`] runs one probe per *different* panel from worker threads
/// while the caller above it holds the lock: those threads are the intended
/// concurrency, and taking the lock per probe would both deadlock on the
/// parent and put the sleeping-panel timeouts back in series.
///
/// A poisoned lock means a probe panicked while holding it. The panic is
/// already reported by [`probe_panels`]' join, the state behind it is a `Mutex<()>`
/// with no state to be inconsistent, so recovering and carrying on is the right
/// answer - the alternative is a settings window that cannot read the monitors
/// again until the app is restarted.
///
/// ponytail: one lock for the whole desk, so a hotkey pressed while a window is
/// listing a sleeping panel waits for that listing (up to three transport
/// timeouts on a dead one). A write of an already-resolved panel is the cheap
/// case and queues behind nothing but the read in flight. Per-panel locks, or a
/// write path that jumps the queue, is the upgrade if a press ever visibly lags.
pub fn with_ddc<T>(f: impl FnOnce() -> T) -> T {
    let _guard = DDC.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    f()
}

/// How long a saved `monitor =` pattern has to be.
///
/// `unique_pattern` takes the shortest substring of a panel's name that no other
/// panel matches, and against a second entry reading "generic pnp monitor" that
/// search used to land on a single character: an ASUS PG32UCWM became
/// `monitor = "3"`, because no other panel's name contains a 3. It works, it is
/// what the config file then holds forever, and nobody reading it back has any way
/// to tell which panel it names. Three characters is still short and is at least a
/// prefix of a real name (`PG3`), so the floor is where the abbreviation stops
/// looking like a typo.
const PATTERN_FLOOR: usize = 3;

/// What the monitor combo shows for `monitor = None`: monswitch drives whichever
/// panel the config names or, when nothing is named, the one panel that answers. Two
/// panels that both answer is an error, not a guess, so this entry is a promise that
/// the app will not pick a panel the user has not chosen. The WinAPI backend gives
/// every panel on a Windows desk the same name, so what tells them apart is the
/// `model(...)` each one publishes in its own capability string - and a desk of
/// panels that publish none has this entry as its only honest choice.
pub const AUTO_LABEL: &str = "auto (DDC monitor)";

/// One monitor a settings window can offer in its combo box.
#[derive(Debug, Clone)]
pub struct DisplayEntry {
    /// What the user reads: the panel's own model name and the DDC id.
    pub label: String,
    /// The value to store in `monitor`: the shortest part of the panel's names no
    /// other panel answers to, at least three characters of it, or the id when the
    /// names can. `None` when nothing tells the panels apart, which is the same as
    /// leaving `monitor` unset and lets [`find_monitor`] pick by probing.
    pub pattern: Option<String>,
}

/// What the UI needs to fill its input controls for one monitor.
#[derive(Debug, Clone, Default)]
pub struct Targets {
    /// VCP 0x60 as it reads right now, `None` when the monitor will not say.
    pub current: Option<u16>,
    /// The input values the capability string declares. Empty when it declares
    /// none or the read failed, which leaves the UI's target control with no items
    /// rather than a list invented for it.
    pub values: Vec<u8>,
}

/// What one sweep of the desk left behind, in the two shapes the settings windows
/// and the hotkey need. Built by [`read_desk`].
///
/// Deliberately not `Clone`: `chosen` holds a refusal, and an `anyhow::Error` is
/// not clonable, so a window that wants a sweep it already has takes it out of
/// its own state and puts it back rather than copying it.
#[derive(Debug)]
pub struct Desk {
    /// One line per panel, for the monitor combo. Always present when the sweep
    /// itself worked, even when `chosen` is a refusal: the refusal is what tells
    /// the user to pick a panel in that very combo.
    pub entries: Vec<DisplayEntry>,
    /// The panel the config names (or the only unambiguous one), or the refusal.
    pub chosen: Result<Chosen>,
}

/// The chosen panel, both ways the app uses it: what the UI shows for it, and the
/// position a later switch writes to without asking the desk again.
#[derive(Debug)]
pub struct Chosen {
    /// The panel's current input and its declared input list, for the target
    /// control. The same two reads [`read_targets`] answers with, from this sweep.
    pub targets: Targets,
    /// The panel's position, desk size, pattern and name: what
    /// [`apply_resolved`] writes to and what the hotkey compares against the
    /// config on every press, so a seed for another panel is re-resolved.
    pub resolved: Resolved,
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

/// Ask every panel position the same DDC question, one worker thread per
/// panel, and return the answers in position order.
///
/// Every transaction against a panel that has gone to sleep costs the full
/// transport timeout (~30 s on Windows), so the serial loops this replaced
/// made a two-panel desk wait twice as long as a one-panel desk to learn the
/// same thing - which is what left the settings window's monitor combo empty
/// for a minute and could stall a hotkey press for tens of seconds. One
/// thread per panel turns the worst case back into one timeout however many
/// panels are asleep.
///
/// `Display` cannot be handed to a worker: it holds the raw platform handle
/// (`PHYSICAL_MONITOR`'s `HMONITOR` on Windows, an `IOAVService` reference on
/// macOS) and `ddc-hi` marks neither `Send` - the compiler says so. So each
/// worker enumerates the desk itself and probes its own position. Enumeration
/// walks the desktop's monitor list and opens a handle; it runs no DDC
/// transaction, so doing it once per thread is cheap, and position `n` is the
/// panel the caller's own enumeration put at `n` unless somebody hot-plugged
/// in between. A panel that vanished, or a probe that panicked, comes back
/// `None` - the same answer a panel that refuses to talk gives, so no caller
/// has to treat it as anything new.
fn probe_panels<T, F>(count: usize, probe: F) -> Vec<Option<T>>
where
    T: Send,
    F: Fn(&mut Display) -> T + Sync,
{
    // Scoped threads: the workers borrow `probe`, and `scope` joins them all
    // before returning, so nothing can outlive it. The caller waits for every
    // panel to answer (or time out); the point is that they do so at once.
    let probe = &probe;
    thread::scope(|s| {
        (0..count)
            .map(|n| {
                s.spawn(move || {
                    let mut mine = Display::enumerate();
                    // `get_mut`, not indexing: this thread's desk can be
                    // shorter than the caller's if a panel went away.
                    mine.get_mut(n).map(probe)
                })
            })
            // Collect the handles before joining any: spawning and joining
            // one at a time would serialise the timeouts straight back in.
            .collect::<Vec<_>>()
            .into_iter()
            .map(|worker| {
                worker.join().unwrap_or_else(|_| {
                    // A panicking probe is a bug in the probe, not a state of
                    // the desk: report that position as silent and let the
                    // switch continue on the panels that did answer.
                    log("a panel probe thread panicked; treating that panel as silent");
                    None
                })
            })
            .collect()
    })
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
///
/// Retries up to three attempts, 200 ms apart, and returns the first one that
/// answers. That is not decoration: this is what makes the read work on macOS at
/// all. Measured on a real Mac against the panel whose input list came out empty
/// without it:
///
/// ```text
/// attempt 1: DDC/CI error: DDC/CI checksum mismatch after 264 ms
/// attempt 2: DDC/CI error: invalid DDC/CI length after 194 ms
/// attempt 3: 1142 bytes in 2863 ms   … model(PG32UCWM) … 60(0F 11 12 1A)
/// ```
///
/// The first attempts commonly fail with a checksum or length error and the third
/// answers, a few seconds in, so asking once was exactly what made the macOS list
/// empty and cost the user a minute of their life to find out. A flaky-but-alive
/// panel now costs under 4 s; a panel that is truly silent costs three transport
/// timeouts before the same `None` a single attempt would have returned, and it
/// pays that in its own [`probe_panels`] worker, so one bad panel cannot make the
/// others wait.
///
/// Unlocked on purpose: [`probe_panels`] runs this once per panel from worker
/// threads while the entry point above holds [`with_ddc`]'s lock, so a lock here
/// would deadlock the caller against itself. Callers outside this module hold the
/// lock themselves (or are the one-shot CLI, where nothing else is running).
pub fn read_panel(display: &mut Display) -> Option<Panel> {
    // The last transport error, kept only for the log line after the third
    // failure: three complaints about one read is three lines too many.
    let mut last_error = String::new();
    for attempt in 1..=3 {
        if attempt > 1 {
            // A short gap so a panel still chewing on the previous request gets
            // a moment before the next one lands on the wire.
            thread::sleep(Duration::from_millis(200));
        }
        match display.handle.capabilities_string() {
            Ok(string) => {
                return Some(Panel {
                    model: caps::model_name(&string),
                    values: caps::parse_input_values(&string),
                });
            }
            Err(e) => last_error = e.to_string(),
        }
    }
    // Three attempts, no answer: the same silence the callers already handle,
    // reached the honest way, and logged as a retried read so the line says the
    // panel was asked three times rather than once.
    log(&format!(
        "capabilities read failed on {} after 3 attempts: {last_error}",
        display.info.id
    ));
    None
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
/// 3. the one panel whose capability string declares an input list, or an error
///    when more than one does;
/// 4. with none declared, the one panel that answers a VCP 0x60 read, or an error
///    when more than one does;
/// 5. an error listing them all.
///
/// Steps 3 and 4 are what makes this work on a Windows desk where nothing is
/// named. The WinAPI backend reads no EDID, so every panel enumerates as "Generic
/// PnP Monitor" with no model and a name the user typed or read off the OSD
/// (`monitor = "PG32UCWM"`) matches none of the fields `ddc-hi` fills in - which is
/// why step 1 also reads the capability string: the panel publishes its name there
/// itself, and that read is what tells the two apart. The cost is one capability
/// read per candidate, every candidate asked at the same moment (see
/// [`choose`]), so even a desk where every panel is asleep waits one transport
/// timeout rather than one per panel; a panel that has stopped answering then
/// loses.
///
/// Both steps refuse to pick when more than one panel qualifies, and that refusal
/// is the point of this function. Two panels that both answer is the normal state
/// of a two-monitor desk, not a pathological one: enumerate gives them in whatever
/// order the backend walked, both take a VCP write, and a write to the panel the
/// user was not looking at returns `Ok` and changes nothing they can see. Every
/// other failure this app has announces itself; that one reports success. So an
/// ambiguous desk is an error naming the panels it could not choose between and
/// saying what to set, and the user chooses once instead of finding out from a
/// screen that went black on the wrong machine.
///
/// The returned [`Panel`] is what the chosen panel's capability string said, or an
/// empty one when it was picked without reading (steps 1 and 2), so a caller that
/// wants the name or the input list asks with [`read_panel`] and pays for the one
/// transaction that the choice did not need.
///
/// Unlocked: it is the internal half of every entry point above, all of which hold
/// [`with_ddc`]'s lock for the whole pick-and-use, and the one outside caller
/// (`main.rs`'s `set`) wraps itself. Calling it without the lock means a second
/// thread may be mid-transaction on the same panel.
pub fn find_monitor(pattern: Option<&str>) -> Result<(Display, Panel)> {
    let mut displays = Display::enumerate();
    if displays.is_empty() {
        bail!("no DDC/CI-capable monitors found (is DDC/CI enabled in the monitor's OSD?)");
    }
    let (idx, mut panels) = choose(pattern, &displays)?;
    // `choose` answers in the same order `enumerate` gave, so one index picks
    // the panel and its capability read out of the two lists together.
    Ok((
        displays.swap_remove(idx),
        panels.swap_remove(idx).unwrap_or_default(),
    ))
}

/// Steps 1 through 5 of [`find_monitor`] against an already-enumerated desk,
/// answering with the chosen panel's index and one capability read per panel
/// in enumeration order (`None` for panels that stayed silent, and for every
/// panel when the choice was made without asking).
///
/// Split out so [`resolve`] can run the same decision and keep only the
/// winner's position, and so the DDC it does is all [`probe_panels`]-
/// concurrent: on a desk with a sleeping panel the wait is one timeout, not
/// one per panel.
///
/// The two choices that cost nothing come first and are kept here rather than in
/// [`decide`]: a pattern the backend can answer without asking the panel, and a
/// desk with one panel. Both are the whole decision on a named macOS panel, so
/// [`resolve`] and [`apply`] read no capability string at all for them;
/// [`read_desk_unlocked`] is where a sweep has already been paid for, and so can
/// afford to run [`decide`] on what it read.
fn choose(pattern: Option<&str>, displays: &[Display]) -> Result<(usize, Vec<Option<Panel>>)> {
    let count = displays.len();
    let needle = pattern.map(|p| p.to_lowercase());

    // The part of step 1 that is free: everything the backend knows without asking
    // the panel, which is all of it on macOS and none of it on Windows.
    if let Some(name) = &needle
        && let Some(idx) = displays
            .iter()
            .position(|d| haystacks(d, None).iter().any(|s| s.contains(name.as_str())))
    {
        // Nothing was read, and the panel list step 5 would print is not needed:
        // an empty slot per panel is the same "nothing known" the callers of a
        // freshly-matched panel already handle.
        return Ok((idx, (0..count).map(|_| None).collect()));
    }

    // Step 2, before the rest of step 1: with one panel there is nothing to choose,
    // so reading its capability string to check a name could only end up returning
    // the same panel a DDC transaction later.
    if count == 1 {
        return Ok((0, (0..count).map(|_| None).collect()));
    }

    // Past here the panels have to be asked. One capability read each, all of
    // them running at once (asked in turn, a desk with a sleeping panel pays
    // the full transport timeout per sleeper, which is what left the settings
    // window staring at an empty combo), and kept for every question below
    // (its name, its input list, and the listing in step 5) rather than read
    // once per question. A probe thread that died or a panel that vanished
    // between the two enumerations reads as the same silence as a panel that
    // would not answer. Every platform asks with the same three attempts (see
    // [`read_panel`]), so a flaky-but-alive panel answers here instead of being
    // mistaken for a silent one, and steps 3 and 4 are what choose when a
    // panel stays silent through all of them.
    let panels: Vec<Option<Panel>> = probe_panels(count, read_panel)
        .into_iter()
        .map(|read| read.flatten())
        .collect();

    let index = decide(pattern, displays, &panels)?;
    Ok((index, panels))
}

/// The part of [`choose`] that needs the capability strings in hand: the name a
/// panel publishes in its own string, the panel that declares an input list, and
/// when none does the one that answers a VCP 0x60 read - with a refusal for a
/// desk where more than one panel qualifies either way.
///
/// The two choices that need no reads are not here: [`choose`] answers the free
/// name match and the one-panel desk before it probes anything, and
/// [`read_desk_unlocked`] repeats the one-panel desk, because a sweep of one panel
/// is not a choice between anything.
///
/// Split out so [`read_desk_unlocked`] can pick its panel from the sweep it has
/// already taken. Deciding from reads that exist is the whole point: the same
/// question asked from scratch would enumerate the desk again and read every
/// panel's capability string again, which is how one window open used to cost two
/// sweeps of the desk and the first hotkey press a third.
fn decide(pattern: Option<&str>, displays: &[Display], panels: &[Option<Panel>]) -> Result<usize> {
    let needle = pattern.map(|p| p.to_lowercase());

    // Step 1, in the same two halves and the same order `choose` splits them
    // around the probe, so that a sweep and a `resolve` of the same desk answer
    // the same pattern with the same panel: the backend's own fields (id, EDID
    // name, manufacturer) first, because a pattern that names a panel that way is
    // the config pointing at it by name, and a second panel that only mentions the
    // same word in its capability string must not outvote it. From `choose` the
    // first half is a re-check that cannot fire - it failed before the probe was
    // worth asking about - and from a sweep it is the half that keeps a named macOS
    // desk from landing on the ambiguity refusal instead of its panel.
    if let Some(name) = &needle {
        if let Some(idx) = displays
            .iter()
            .position(|d| haystacks(d, None).iter().any(|s| s.contains(name.as_str())))
        {
            return Ok(idx);
        }

        // The rest of step 1: the name the panel publishes in its own capability
        // string. On the desk this was built for, this is the step that picks the
        // ASUS over the LG.
        if let Some(idx) = panels.iter().position(|panel| {
            caps_model(panel.as_ref()).is_some_and(|m| m.to_lowercase().contains(name.as_str()))
        }) {
            return Ok(idx);
        }
    }

    // Step 3. A panel that goes to the trouble of listing its inputs is one this
    // app is for, which is a stronger claim than not timing out on one VCP code.
    let declared: Vec<usize> = panels
        .iter()
        .enumerate()
        .filter(|(_, panel)| panel.as_ref().is_some_and(|read| !read.values.is_empty()))
        .map(|(n, _)| n)
        .collect();
    if declared.len() > 1 {
        return Err(ambiguous(
            "declares an input list",
            &declared,
            displays,
            panels,
            pattern,
        ));
    }

    // Step 4, and only with nothing declared: it distinguishes nothing that step 3
    // already settled, and a dead panel answers it only after its timeout.
    let chosen = match declared.first() {
        Some(idx) => Some(*idx),
        None => {
            // Every candidate is asked rather than stopping at the first that says
            // yes, because "more than one answered" is the answer needed here -
            // and all of them at once, because on a desk this far down, every
            // sleeper left until here is a full timeout and they can wait
            // together. A silent probe thread counts as not answering.
            let answering: Vec<usize> = probe_panels(displays.len(), |d| {
                d.handle.get_vcp_feature(INPUT_SELECT).is_ok()
            })
            .into_iter()
            .enumerate()
            .filter_map(|(n, answered)| matches!(answered, Some(true)).then_some(n))
            .collect();
            if answering.len() > 1 {
                return Err(ambiguous(
                    "answers input select",
                    &answering,
                    displays,
                    panels,
                    pattern,
                ));
            }
            answering.first().copied()
        }
    };
    if let Some(idx) = chosen {
        return Ok(idx);
    }

    // Probing means asking every panel, so the failure listing has to be
    // taken after the reads that produced these names, from what came back.
    let list: Vec<String> = displays
        .iter()
        .zip(panels)
        .map(|(d, panel)| describe(d, caps_model(panel.as_ref())))
        .collect();
    Err(anyhow!(
        "several monitors found, none matched {needle:?}, none declared an input list and none answered input select:\n  {}",
        list.join("\n  ")
    ))
}

/// What [`resolve`] decided about a desk, kept so the hotkey path does not pay
/// for a capability read on every press.
///
/// A tray app switches dozens of times per session; the decision costs one DDC
/// transaction per panel - up to a full timeout each when a panel is asleep -
/// and paying that again per press is what made a hotkey stall for tens of
/// seconds. The pattern names a panel that can be found by index once the desk
/// has been enumerated, and enumeration runs no DDC, so a later press
/// re-enumerates and indexes instead of re-asking.
#[derive(Debug, Clone)]
pub struct Resolved {
    /// The chosen panel's position in `Display::enumerate()`'s order.
    pub index: usize,
    /// How many panels existed when the choice was made. A desk that now
    /// enumerates a different number has lost, gained or re-ordered panels,
    /// and that is what makes [`apply_resolved`] re-resolve rather than write
    /// to whatever sits at the old position.
    pub panels: usize,
    /// The `monitor =` pattern this answers. The hotkey handler compares it
    /// with the config it just re-read: a different pattern means the user
    /// picked another panel in the settings window and the resolution is
    /// stale.
    pub pattern: Option<String>,
    /// The chosen panel's `model(...)` from the capability read the decision
    /// already made, kept so the panel line a switch logs still names the
    /// panel - the one thing that tells two identical panels apart after the
    /// fact - without a fresh read. `None` when the decision matched without
    /// reading, or the panel publishes no name.
    pub model: Option<String>,
}

/// Run the [`find_monitor`] decision and keep the answer: the panel's position,
/// the desk size it was an index into, and the two strings a later switch by
/// that position needs. This is the DDC-asking half of a switch; do it once
/// and reuse the result through [`apply_resolved`].
///
/// Holds [`with_ddc`]'s lock across the whole decision: the probing that picks a
/// panel is a capability read per candidate, and a second thread asking the same
/// desk its own questions at the same time is what makes those reads come back
/// broken rather than slow.
pub fn resolve(pattern: Option<&str>) -> Result<Resolved> {
    with_ddc(move || resolve_unlocked(pattern))
}

/// [`resolve`]'s decision with no lock of its own, for [`apply`], which takes it
/// once for the resolve and the write together.
fn resolve_unlocked(pattern: Option<&str>) -> Result<Resolved> {
    decide_pair(pattern).map(|(_, r)| r)
}

/// `resolve` with the enumeration the index belongs to, for `apply_resolved`'s
/// re-resolve: the new index has to be an index into the same enumeration it
/// was chosen from, not into another walk of a desk that is busy changing.
fn decide_pair(pattern: Option<&str>) -> Result<(Vec<Display>, Resolved)> {
    let displays = Display::enumerate();
    if displays.is_empty() {
        bail!("no DDC/CI-capable monitors found (is DDC/CI enabled in the monitor's OSD?)");
    }
    let (index, panels) = choose(pattern, &displays)?;
    // The record first, while the enumeration it counts panels in is still a
    // borrow: the tuple below moves that enumeration out to the caller.
    let resolved = resolution(index, &displays, &panels, pattern);
    Ok((displays, resolved))
}

/// What a decision leaves behind, from the desk it was made against and the
/// reads it was made from: the winner's position, the size of the desk that
/// position indexes, and the two strings a switch by that position still needs.
///
/// Built here rather than at each call site so [`resolve`]'s cache and
/// [`read_desk_unlocked`]'s are the same record: a press that arrives with a
/// seeded one and a press that resolves its own differ in nothing but who paid
/// for the sweep.
fn resolution(
    index: usize,
    displays: &[Display],
    panels: &[Option<Panel>],
    pattern: Option<&str>,
) -> Resolved {
    Resolved {
        index,
        panels: displays.len(),
        pattern: pattern.map(str::to_string),
        model: panels
            .get(index)
            .and_then(|slot| slot.as_ref())
            .and_then(|read| read.model.clone()),
    }
}

/// The name a user recognises for one panel: what it calls itself in its capability
/// string, what the backend read for it, and only then the id, which is what the
/// two panels have most chance of sharing.
fn panel_name(d: &Display, panel: Option<&Panel>) -> String {
    caps_model(panel)
        .map(str::to_string)
        .or_else(|| d.info.model_name.clone())
        .unwrap_or_else(|| d.info.id.clone())
}

/// The error for a desk where several panels claim to be the one this app is for.
///
/// Naming them is the whole message: the user has to see which ones the app could
/// not tell apart, and the fix is one line in the config or one click in the
/// settings window, either of which is written down here rather than left to be
/// found. `claim` is what they all did - declared an input list, or answered input
/// select - so the sentence says which question the desk failed to answer.
///
/// A panel that publishes no name is called "Generic PnP Monitor" by the WinAPI
/// backend, so two of them produce the same word twice and the message says nothing.
/// When the names are not all distinct the id goes on the end of each, which is the
/// only other thing that separates them.
fn ambiguous(
    claim: &str,
    candidates: &[usize],
    displays: &[Display],
    panels: &[Option<Panel>],
    pattern: Option<&str>,
) -> anyhow::Error {
    let names: Vec<String> = candidates
        .iter()
        .map(|n| panel_name(&displays[*n], panels[*n].as_ref()))
        .collect();
    let shared = (0..names.len()).any(|a| (a + 1..names.len()).any(|b| names[a] == names[b]));
    let named: Vec<String> = if shared {
        candidates
            .iter()
            .map(|n| base_label(&displays[*n], caps_model(panels[*n].as_ref())))
            .collect()
    } else {
        names
    };
    let asked = match pattern {
        Some(name) => format!("`monitor = \"{name}\"` names none of them. "),
        None => String::new(),
    };
    anyhow!(
        "more than one monitor {claim}: {}\n\
         {asked}monswitch will not guess which one to write to: a switch on the wrong \
         panel reports success and changes nothing you can see. Set `monitor` in {} to \
         one of these names, or pick it in the settings window.",
        named.join(", "),
        config::config_path().display(),
    )
}

/// Every connected monitor, for a combo box. Holds [`with_ddc`]'s lock for the
/// whole listing, so a second reader of the same desk waits its turn instead of
/// interleaving transactions with this one.
///
/// Nothing in this app calls it since both settings windows started reading the
/// desk once at startup ([`read_desk`], whose `entries` is exactly what this
/// returns): a window that wanted its combo from here would be paying for a
/// second sweep of every panel. It stays as the listing entry point - the shape a
/// combo box needs, and the one question that does not need a chosen panel - and
/// `entries` is where that shape is built, shared with the desk read.
#[allow(dead_code)]
pub fn list_displays() -> Result<Vec<DisplayEntry>> {
    with_ddc(list_displays_unlocked)
}

/// Every connected monitor, for a combo box.
///
/// Reads every panel's capability string, which is where the only name a Windows
/// panel has is written - macOS panels answer the same read, flakily, and it is
/// the string behind the input lists below - so every platform is asked, through
/// [`read_panel`]'s retries. That read is a DDC transaction per panel, all of
/// them run at once by [`probe_panels`] so a sleeping panel cannot hold the combo
/// empty for its timeout and then hand over to the next sleeper's; the caller runs
/// this on a worker thread rather than in the window procedure, because it cannot
/// pump window messages while it waits either way.
fn list_displays_unlocked() -> Result<Vec<DisplayEntry>> {
    let displays = Display::enumerate();
    if displays.is_empty() {
        bail!("no DDC/CI-capable monitors found (is DDC/CI enabled in the monitor's OSD?)");
    }
    // One capability read per panel, concurrently, kept at the panel's own
    // position: a vanished panel or a dead probe thread reads as the same
    // silence as a panel that would not answer.
    let panels: Vec<Option<Panel>> = probe_panels(displays.len(), read_panel)
        .into_iter()
        .map(|read| read.flatten())
        .collect();
    Ok(entries(&displays, &panels))
}

/// The combo's items for an enumerated desk whose capability strings have been
/// read: one line per panel, in enumeration order, with the `[#n]` suffix on the
/// labels that repeat.
///
/// Split out of [`list_displays_unlocked`] because the desk read has the same two
/// lists in hand and has to answer for the same combo: what the sweep is for is
/// not a second opinion about what the panels are called.
fn entries(displays: &[Display], panels: &[Option<Panel>]) -> Vec<DisplayEntry> {
    let mut entries: Vec<DisplayEntry> = displays
        .iter()
        .zip(panels)
        .enumerate()
        .map(|(n, (d, panel))| DisplayEntry {
            label: base_label(d, caps_model(panel.as_ref())),
            pattern: unique_pattern(n, displays, panels),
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
    entries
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
/// second one appears; the id when there are no names. Never shorter than
/// [`PATTERN_FLOOR`].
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
            .iter()
            .flatten()
            .next()
            .cloned()
            .or_else(|| Some(displays[monitor].info.id.clone()));
    }

    for name in names.iter().flatten() {
        if let Some(needle) = shortest_unique(name, &others) {
            return Some(needle);
        }
    }

    // Nothing the names offer is unique at the floor or longer. What is left is the
    // whole of a name - the most a user can read back and recognise - and then the
    // id. Both are only worth saving when no other panel matches them: the whole name
    // failed the test above only in the case where it is shorter than the floor, and
    // a whole name two panels share is the coin toss this function exists to refuse.
    for name in names.iter().flatten() {
        if !others.iter().any(|h| h.contains(&name.to_lowercase())) {
            return Some(name.clone());
        }
    }

    // The id is the last word, and when another panel shares it too there is no
    // pattern left to save.
    let id = displays[monitor].info.id.clone();
    if others.iter().any(|h| h.contains(&id.to_lowercase())) {
        None
    } else {
        Some(id)
    }
}

/// The shortest substring of `name` that appears in none of `others`, which are
/// already lowercased, is at least [`PATTERN_FLOOR`] characters long and holds no
/// whitespace. Shortest first, then leftmost. `None` when the name is shorter than
/// the floor or every substring that fits appears in another panel too.
///
/// Walked in `char`s rather than bytes: names come off the wire and a non-ASCII one
/// must not panic on a slice.
fn shortest_unique(name: &str, others: &[String]) -> Option<String> {
    let chars: Vec<char> = name.chars().collect();
    if chars.len() < PATTERN_FLOOR {
        return None;
    }
    for len in PATTERN_FLOOR..=chars.len() {
        for start in 0..=chars.len() - len {
            let needle: String = chars[start..start + len].iter().collect();
            // A needle holding a space is a name cut in half: `monitor = "LG "` is
            // `monitor = "LG"` to whoever reads the file, with the difference between
            // them invisible, and a value that cannot be seen cannot be checked or
            // retyped. Nothing unique inside one word is what sends `unique_pattern`
            // to the whole name, which is always readable.
            if needle.contains(char::is_whitespace) {
                continue;
            }
            if others.iter().any(|h| h.contains(&needle.to_lowercase())) {
                continue;
            }
            return Some(needle);
        }
    }
    None
}

/// Read the current input and the declared input list from one monitor. Holds
/// [`with_ddc`]'s lock across the pick and both reads, so a desk sweep or a hotkey
/// press cannot start its own transactions on that panel in between.
///
/// Both settings windows still call this for the two refreshes that need nothing
/// else: another monitor picked in the combo, and the Reset that names a different
/// panel. The sweep the app does at startup ([`read_desk`]) answers the same two
/// reads for the panel the config names, in company with the listing.
pub fn read_targets(monitor: Option<&str>) -> Result<Targets> {
    with_ddc(move || read_targets_unlocked(monitor))
}

/// [`read_targets`]'s pick and reads: [`find_monitor`], then [`read_targets_of`]
/// on the panel it chose. What stays an error is never reaching the panel at all:
/// enumeration or the pick failing means there is no monitor to say anything
/// about, and the window has to say that. A desk the pick cannot choose between is
/// the pick's refusal, said in [`decide`]'s words.
fn read_targets_unlocked(monitor: Option<&str>) -> Result<Targets> {
    let (mut mon, panel) = find_monitor(monitor)?;
    Ok(read_targets_of(&mut mon, panel))
}

/// The two reads of a panel that has already been chosen: its current input and
/// the input list its capability string declares, in the order that keeps them
/// from costing each other. Shared by [`read_targets_unlocked`] and
/// [`read_desk_unlocked`], which is why the order and the soft failures are said
/// once here instead of in both callers.
///
/// Both reads are soft where silence is a real answer: a panel with no Input
/// Select, or one whose capability string declares no `60(...)`, is a normal
/// monitor, not a failed request - `values` stays empty, which leaves the UI's
/// target control with no items to offer, `current` becomes `None`, which the UI
/// shows as unknown rather than a guessed value, and the log says what could not
/// be read. A capability read that failed outright on all three [`read_panel`]
/// attempts is soft the same way: the list stays empty and the failure goes to
/// the log, because throwing away a `current` the panel *did* answer with is the
/// worse outcome - that is what an `Err` here used to do, and the window paid
/// for it by blanking the current value as well as the list.
fn read_targets_of(mon: &mut Display, panel: Panel) -> Targets {
    // The order of the two reads below is not interchangeable: this one is a
    // single register round trip and the value the window cannot render without,
    // and the list behind it is a 1.1 kB read that this panel is known to fail
    // twice before answering (see [`read_panel`]). Asking for the big flaky one
    // first is how a half-read reply leaves the handle in no state to answer the
    // small one, which is what put `-` in the Current input field while the same
    // panel answered `monswitch set` all day. So: input select now, capability
    // string after, whatever the list ends up saying.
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
    // again to find out nothing new) or that the panel was chosen without a read
    // at all - matched by name, or the only one here.
    let values = if !panel.values.is_empty() {
        panel.values
    } else {
        match read_panel(mon) {
            Some(read) => read.values,
            // Three attempts and no answer leaves the list empty, which the UI
            // shows as no items with the field still editable: what the panel
            // declared is unknown, but what it answered for 0x60 above stands.
            // An `Err` from here used to blank that as well, which is how a
            // working current value got lost over a missing list.
            None => {
                log("input list unreadable; the target control keeps no items");
                Vec::new()
            }
        }
    };

    Targets { current, values }
}

/// One sweep of the desk: every panel's name, the chosen panel's readings, and
/// the position the hotkey can cache, all from a single enumerate + probe.
/// Holds [`with_ddc`]'s lock for the whole thing, so nothing else can be
/// mid-transaction on a panel this is reading.
pub fn read_desk(monitor: Option<&str>) -> Result<Desk> {
    with_ddc(move || read_desk_unlocked(monitor))
}

/// [`read_desk`]'s sweep: one enumeration, one capability read per panel, and
/// then only decisions and the chosen panel's own two reads.
///
/// The arithmetic this replaces: the settings window used to start two jobs when
/// it opened - the combo's listing and the input read - and both enumerate the
/// desk and read every panel's capability string, so the window waited through
/// two sweeps in series behind the one hardware lock. The hotkey's first press
/// was a third, because its cached index started empty and `resolve` asks the
/// desk the same questions. One sweep, and the `Resolved` that comes out of it
/// handed to `hotkey::HotkeyController::seed`, leaves the window and the first
/// press costing no DDC reads at all.
fn read_desk_unlocked(monitor: Option<&str>) -> Result<Desk> {
    let mut displays = Display::enumerate();
    if displays.is_empty() {
        bail!("no DDC/CI-capable monitors found (is DDC/CI enabled in the monitor's OSD?)");
    }
    // The sweep itself: one capability read per panel, concurrently, kept at the
    // panel's own position. Everything below is answered from these reads.
    let mut panels: Vec<Option<Panel>> = probe_panels(displays.len(), read_panel)
        .into_iter()
        .map(|read| read.flatten())
        .collect();
    let entries = entries(&displays, &panels);
    // Step 2 of the decision, kept out of [`decide`] for the reason `choose` keeps
    // it out too: one panel is not a choice, whatever that panel answered. Without
    // it the one panel that declares no inputs and does not answer input select
    // would be a refusal here and a monitor `read_targets` drives every day.
    let decision = match displays.len() {
        1 => Ok(0),
        _ => decide(monitor, &displays, &panels),
    };
    let chosen = match decision {
        // A desk this app cannot choose between is an answer, not a failed read:
        // the combo has to fill from `entries` to give the user the panel to pick,
        // and the refusal is the sentence that tells them to pick it.
        Err(e) => Err(e),
        // Defensive: `decide` answers with a position in the two lists it was
        // handed, and [`probe_panels`] returns one slot per enumeration slot, so
        // an index outside both is the desk changing shape inside one sweep. It is
        // said rather than indexed past.
        Ok(index) if index >= displays.len() || index >= panels.len() => Err(anyhow!(
            "chosen monitor #{index} is not on a desk of {}",
            displays.len()
        )),
        Ok(index) => {
            // The cached decision is taken before the panel's own read is moved
            // out of the sweep, because the `model(...)` it keeps is one of the
            // things that read answered.
            let resolved = resolution(index, &displays, &panels, monitor);
            let panel = panels[index].take().unwrap_or_default();
            Ok(Chosen {
                targets: read_targets_of(&mut displays[index], panel),
                resolved,
            })
        }
    };
    Ok(Desk { entries, chosen })
}

/// Write what the config asks for, to the panel a [`resolve`] picked. Holds
/// [`with_ddc`]'s lock from the enumeration through the last write, which is the
/// window's "Switch now" and the hotkey's press lined up behind each other rather
/// than writing to a panel some other thread is mid-read on.
pub fn apply_resolved(cfg: &Config, r: &mut Resolved) -> Result<String> {
    with_ddc(move || apply_resolved_unlocked(cfg, r))
}

/// Write what the config asks for, to the panel a [`resolve`] picked: the
/// pre-writes in order, then Input Select.
///
/// The fast path reads no capability string. It enumerates - opening handles
/// is all that is, no DDC - and while the desk still has the number of panels
/// the decision was made against, writes to `r.index`. A different count means
/// panels came or went and every position may have moved, so the decision runs
/// again and `r` is updated before anything is written; the caller's cache is
/// then correct for the next press too.
///
/// A resolution made while a second panel was asleep is deliberately kept
/// across that panel waking: `resolve` refuses a desk where two panels
/// declare inputs, so a fresh probe after the wake would refuse a switch the
/// user has made from this desk a hundred times. Until the panel *count*
/// changes, the cached index is the one case where it is *more* correct than
/// re-asking, and it stays in use.
///
/// Assumes the caller already waited `delay_ms` if it wanted to. The `Ok`
/// value and the failure of a write are [`apply`]'s.
fn apply_resolved_unlocked(cfg: &Config, r: &mut Resolved) -> Result<String> {
    let mut displays = Display::enumerate();
    if displays.len() != r.panels {
        // The desk changed under the cache: decide again, against the very
        // enumeration the new index comes from, and hand the caller the
        // refreshed answer.
        let (fresh, next) = decide_pair(cfg.monitor.as_deref())?;
        displays = fresh;
        *r = next;
    }
    // Defensive: `decide_pair` only ever indexes within its own enumeration,
    // and the count check above held, so this is the desk changing twice in
    // the space of one switch. A failed write clears the caller's cache.
    let Some(mon) = displays.get_mut(r.index) else {
        bail!(
            "monitor #{} is gone from a desk of {}; switch again to re-resolve",
            r.index,
            displays.len()
        );
    };
    write(mon, cfg)?;
    Ok(describe(mon, r.model.as_deref()))
}

/// The DDC writes of a switch against a chosen panel: the pre-writes in order,
/// each followed by [`WRITE_GAP`], then Input Select itself.
fn write(mon: &mut Display, cfg: &Config) -> Result<()> {
    for w in &cfg.pre_writes {
        mon.handle
            .set_vcp_feature(w.code, w.value)
            .with_context(|| format!("writing VCP 0x{:02X} = 0x{:X}", w.code, w.value))?;
        thread::sleep(WRITE_GAP);
    }
    mon.handle
        .set_vcp_feature(INPUT_SELECT, cfg.target_input)
        .with_context(|| format!("setting input to 0x{:X}", cfg.target_input))
}

/// Write what the config asks for, resolving the panel from scratch first:
/// [`resolve`] followed by [`apply_resolved`].
///
/// This is the one-shot path - `monswitch switch` and the settings windows'
/// "Switch now" - where there is nothing to cache. The hotkey keeps its
/// [`Resolved`] across presses and calls [`apply_resolved`] directly.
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
    // One lock for the resolve and the write together. Calling the locked
    // [`resolve`] and [`apply_resolved`] from here would be twice the waiting and
    // one deadlock (the lock is not reentrant), and it would let another reader
    // of the same panel in between the decision and the write.
    with_ddc(move || {
        let mut r = resolve_unlocked(cfg.monitor.as_deref())?;
        apply_resolved_unlocked(cfg, &mut r)
    })
}

/// Dump each panel's capability string, with retries and timings. Holds
/// [`with_ddc`]'s lock for the whole report.
pub fn caps_report() -> Result<()> {
    with_ddc(caps_report_unlocked)
}

/// A capability string per panel, with retries and timings.
/// Diagnostic only: the settings windows never call this.
///
/// The symptom this answers: on macOS the capability read can block for the full
/// transport timeout (~30 s) and then return nothing, while the same panel answers
/// instantly on Windows. [`read_panel`] retries three times but logs only the last
/// complaint, so it cannot tell the operator which situation a desk is in - so this
/// asks the question directly, three times per panel, and prints how long each
/// answer took.
/// "Slow but works", "always empty" and "the call is not implemented and blocks"
/// are three different futures for the macOS window's input list, and only the
/// timings separate them.
///
/// Serial on purpose: retries and per-attempt durations are the measurement, and
/// [`probe_panels`]-style concurrency would blur exactly what is being measured.
/// The three attempts of a panel are buffered and printed after they have all
/// run, so the `[n]` header can carry the caps model like `list` does; the
/// operator waits on the panel either way, not on the printing. An error on all
/// three attempts is the panel's answer, not the command's failure: the line says
/// so and the next panel is asked too.
fn caps_report_unlocked() -> Result<()> {
    let mut displays = Display::enumerate();
    if displays.is_empty() {
        println!("No DDC/CI-capable monitors found.");
    }
    for (n, d) in displays.iter_mut().enumerate() {
        // Printed before the first request so a panel that blocks for its whole
        // timeout still shows which one is being probed: on macOS that is the
        // difference between "hung" and "waiting on the wire".
        println!("[{n}] {}", describe(d, None));
        for attempt in 1..=3 {
            if attempt > 1 {
                // A short gap so a panel still chewing on the previous request
                // gets a moment before the next one lands on the wire.
                thread::sleep(Duration::from_millis(200));
            }
            // `Instant` straddles only the DDC call; formatting never counts.
            let start = Instant::now();
            let outcome = d.handle.capabilities_string().map_err(|e| e.to_string());
            let ms = start.elapsed().as_millis();
            match outcome {
                Ok(bytes) => {
                    println!("  attempt {attempt}: {} bytes in {ms} ms", bytes.len());
                    print_wrapped("ascii", &escape_ascii(&bytes));
                    print_wrapped("hex", &hex_bytes(&bytes));
                    // Parser verdict next to the raw bytes, so an operator can
                    // see whether `model(...)`/`60(...)` were read as they look.
                    println!(
                        "  model: {}",
                        caps::model_name(&bytes).as_deref().unwrap_or("none")
                    );
                    let values = caps::parse_input_values(&bytes);
                    // Decimals, matching how the bytes look to a human counting
                    // hex by hand: the operator compares this against `60(...)`.
                    let listed: Vec<String> = values.iter().map(|v| v.to_string()).collect();
                    let inputs = if values.is_empty() {
                        "none".to_string()
                    } else {
                        listed.join(", ")
                    };
                    println!("  inputs: {inputs}");
                }
                Err(e) => println!("  attempt {attempt}: {e} after {ms} ms"),
            }
        }
    }
    Ok(())
}

/// A capability string as one line of printable ASCII: visible characters stay,
/// everything else (tabs, the newlines some panels fold on, vendor bytes) becomes
/// `.` so the line cannot break the report's own layout.
fn escape_ascii(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|&b| {
            if b.is_ascii_graphic() || b == b' ' {
                b as char
            } else {
                '.'
            }
        })
        .collect()
}

/// The same bytes as lowercase hex, space-separated so an operator can count to
/// an offset in the wrapped output.
fn hex_bytes(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// One `label: text` entry, wrapped at ~100 columns with continuation lines
/// aligned under the text. Chunks by `char`s because the escaped string is
/// already pure ASCII by construction, and counting columns by byte would be a
/// panic on anything else.
fn print_wrapped(label: &str, text: &str) {
    let head = format!("  {label}: ");
    let chars: Vec<char> = text.chars().collect();
    if chars.is_empty() {
        // A zero-byte read is a result worth seeing, not a line to swallow.
        println!("{}", head.trim_end());
        return;
    }
    for (i, chunk) in chars.chunks(100).enumerate() {
        let line: String = chunk.iter().collect();
        if i == 0 {
            println!("{head}{line}");
        } else {
            // Same indent as the first line's text, without the label.
            println!("{}{line}", " ".repeat(head.chars().count()));
        }
    }
}
