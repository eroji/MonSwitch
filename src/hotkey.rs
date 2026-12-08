//! The global hotkey, registered for the life of the process and swappable at
//! runtime.
//!
//! The settings windows need two things the CLI never did: to change the combo
//! while the app is running, and to let go of it while the user records a new
//! one. Both are the manager's job, so it lives here instead of inline in the
//! event loop, and the release handler it installs reads the live combo from a
//! shared cell rather than capturing one hotkey for good.

use crate::{ddc, log};
use anyhow::{Result, anyhow};
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState, hotkey::HotKey};
use monswitch::config::{self, LoadStatus};
use monswitch::keycombo::KeyCombo;
use monswitch::vesa;
use std::{
    str::FromStr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    thread,
    time::Duration,
};

/// What the handler must ignore: no combo is live. A real id is
/// `(modifiers << 16) | key_code`, nowhere near this.
const NO_HOTKEY: u32 = u32::MAX;

/// The wait after a switch before another press counts again, long enough for
/// the monitor to re-sync and the keyboard to land on the other machine.
const REARM: Duration = Duration::from_millis(1000);

/// The state the process-wide handler reads. `global-hotkey` keeps its handler
/// in a `OnceCell`, so it can be installed once and cannot capture `self`; the
/// live id and the busy flag are how it stays in step with the controller.
struct Live {
    /// Id of the registered hotkey, [`NO_HOTKEY`] while suspended.
    id: AtomicU32,
    /// Set while a switch is running or still settling, so a held combo cannot
    /// fire twice.
    busy: AtomicBool,
    /// The panel the hotkey writes to, once resolved, and `None` before the
    /// first press and after any failure. The decision behind it costs one
    /// capability read per panel (a full timeout each when a panel is asleep)
    /// and a tray app switches dozens of times per session, so the desk is
    /// probed once and later presses switch by the cached index - see
    /// [`ddc::resolve`] and [`ddc::apply_resolved`]. A process that read the desk
    /// for its own reasons at startup hands the answer in through
    /// [`HotkeyController::seed`] instead of waiting for a press to pay for it.
    resolved: Mutex<Option<ddc::Resolved>>,
}

/// Owns the hotkey registration. Keep one alive for the process, created on the
/// thread that runs the event loop.
pub struct HotkeyController {
    manager: GlobalHotKeyManager,
    /// The last combo that registered successfully: what `resume` puts back.
    registered: Option<HotKey>,
    live: Arc<Live>,
}

impl HotkeyController {
    /// Create the manager and install the release handler.
    pub fn new() -> Result<Self> {
        let manager = GlobalHotKeyManager::new().map_err(|e| anyhow!("hotkey manager: {e}"))?;
        let live = Arc::new(Live {
            id: AtomicU32::new(NO_HOTKEY),
            busy: AtomicBool::new(false),
            resolved: Mutex::new(None),
        });

        let handler = Arc::clone(&live);
        GlobalHotKeyEvent::set_event_handler(Some(move |ev: GlobalHotKeyEvent| {
            // Fire on release so the keys are up before the keyboard changes
            // hosts, and ignore anything that is not the combo on screen.
            if ev.id != handler.id.load(Ordering::SeqCst) || ev.state != HotKeyState::Released {
                return;
            }
            if handler.busy.swap(true, Ordering::SeqCst) {
                return;
            }
            let live = Arc::clone(&handler);
            thread::spawn(move || {
                // The press follows the file on disk: both UIs save before they
                // report a change, so a hotkey and a delay the user did not save
                // cannot fire. `load_status` is used rather than the CLI's
                // `load_config` because writing a template is never the right
                // answer to a key press.
                let cfg = match config::load_status() {
                    LoadStatus::Ok(cfg) => Some(cfg),
                    LoadStatus::Missing(path) => {
                        log(&format!("switch failed: no config at {}", path.display()));
                        None
                    }
                    LoadStatus::Invalid(path, msg) => {
                        log(&format!("switch failed: parsing {}: {msg}", path.display()));
                        None
                    }
                };
                if let Some(cfg) = cfg {
                    // The grace period the config asks for, so the keys are up
                    // before the USB hub moves.
                    thread::sleep(Duration::from_millis(cfg.delay_ms));
                    // Resolve the panel once and switch by its index after:
                    // the probing path reads every panel's capability string,
                    // and paying that - up to a transport timeout per sleeping
                    // panel - on every press is what stalled the hotkey for
                    // tens of seconds. `apply_resolved` still checks the panel
                    // count, and a changed `monitor` setting re-resolves
                    // through the pattern compare below. A poisoned lock means
                    // a press died mid-switch, not that the cache is wrong:
                    // take the guard rather than kill the handler thread.
                    let mut cached = live.resolved.lock().unwrap_or_else(|e| e.into_inner());
                    if cached.as_ref().is_none_or(|r| r.pattern != cfg.monitor) {
                        // Nothing was seeded (nothing has read the desk since this
                        // process started), or the config names a panel other than
                        // the one the seed was made for: ask the desk once, now.
                        *cached = match ddc::resolve(cfg.monitor.as_deref()) {
                            Ok(r) => Some(r),
                            Err(e) => {
                                log(&format!("switch failed: {e:#}"));
                                None
                            }
                        };
                    }
                    if let Some(r) = cached.as_mut() {
                        match ddc::apply_resolved(&cfg, r) {
                            // The panel's own line, not just "it worked": with two
                            // identical panels on the desk this is the only record of
                            // which one the write reached. The value is in the same
                            // plain decimal the windows and the config use.
                            Ok(panel) => log(&format!(
                                "switched input to {target} on {panel}",
                                target = vesa::describe(cfg.target_input),
                            )),
                            Err(e) => {
                                // A failed write may mean the panel is not where
                                // the cached index says it is: drop the cache so
                                // the next press re-resolves from the desk itself.
                                *cached = None;
                                log(&format!("switch failed: {e:#}"));
                            }
                        }
                    }
                    // Ignore stray repeats while the monitor re-syncs.
                    thread::sleep(REARM);
                }
                live.busy.store(false, Ordering::SeqCst);
            });
        }));

        Ok(HotkeyController {
            manager,
            registered: None,
            live,
        })
    }

    /// Hand over a resolution the caller has already paid for.
    ///
    /// Both settings windows read the desk once at startup ([`ddc::read_desk`]),
    /// and the record of which panel that picked is the same shape the press
    /// handler caches. Seeding it is what takes the sweep out of the first press:
    /// without a seed that press runs `ddc::resolve` - one capability read per
    /// panel, a full timeout each when a panel is asleep - inside the handler,
    /// before it has written anything, which is why only the first press used to
    /// be the slow one.
    ///
    /// A seed is not trusted. The handler compares `Resolved::pattern` with the
    /// `monitor` of the config it re-reads on this press (see the compare in
    /// `new`), so a panel the user picked after the sweep - or a sweep that named
    /// no panel because the desk refused to choose - re-resolves from the desk
    /// rather than writing to a position this seed guessed.
    pub fn seed(&self, resolved: ddc::Resolved) {
        // A poisoned lock is a press that died mid-switch, the same case the
        // handler takes the guard on rather than killing its own thread.
        *self
            .live
            .resolved
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(resolved);
    }

    /// Register `spec`, keeping whatever was working if the new combo is
    /// refused. Taking the old one out first is what frees the keys and stops
    /// two combos from firing for the same press.
    ///
    /// A successful call also ends a `suspend`: the combo the user just saved is
    /// the one they want live.
    pub fn apply(&mut self, spec: &str) -> Result<()> {
        // `keycombo` first: its error names the token that is wrong, where the
        // crate's own parse error only says it could not recognise the string.
        let combo = KeyCombo::parse(spec).map_err(|e| anyhow!("bad hotkey {spec:?}: {e}"))?;
        let next =
            HotKey::from_str(&combo.spec()).map_err(|e| anyhow!("bad hotkey {spec:?}: {e}"))?;

        let previous = self.registered.take();
        if let Some(previous) = previous {
            // Unregistering can only fail because it is already gone, which is
            // the state wanted here.
            let _ = self.manager.unregister(previous);
        }

        match self.manager.register(next) {
            Ok(()) => {
                self.set_live(next);
                log(&format!("hotkey registered: {}", next.into_string()));
                Ok(())
            }
            Err(e) => {
                // A refusal has to leave a record: another app holding the combo
                // leaves this one running, looking fine and doing nothing when the
                // key is pressed, and the window is closed long before that is
                // noticed. `run` puts the same failure in its startup line; this one
                // names the combo and the reason the OS gave.
                log(&format!("hotkey {spec:?} refused: {e}"));
                // Put back what was working before reporting the failure.
                if let Some(previous) = previous
                    && self.manager.register(previous).is_ok()
                {
                    self.set_live(previous);
                    log(&format!(
                        "kept hotkey {} after {spec:?} was refused",
                        previous.into_string()
                    ));
                }
                Err(anyhow!(
                    "could not register {spec:?} (already taken by another app?): {e}"
                ))
            }
        }
    }

    /// Give up the hotkey so a capture field sees the keystrokes. The combo is
    /// remembered for `resume`.
    pub fn suspend(&mut self) {
        if let Some(registered) = self.registered {
            let _ = self.manager.unregister(registered);
        }
        self.live.id.store(NO_HOTKEY, Ordering::SeqCst);
    }

    /// Re-register the last combo that worked, after a capture. A no-op when
    /// there is nothing to restore or it is already live.
    pub fn resume(&mut self) -> Result<()> {
        let Some(registered) = self.registered else {
            return Ok(());
        };
        if self.live.id.load(Ordering::SeqCst) == registered.id() {
            return Ok(());
        }
        self.manager.register(registered).map_err(|e| {
            anyhow!(
                "could not restore {} (taken by another app while the capture was open?): {e}",
                registered.into_string()
            )
        })?;
        self.live.id.store(registered.id(), Ordering::SeqCst);
        Ok(())
    }

    /// Make `hotkey` the registration the handler acts on.
    fn set_live(&mut self, hotkey: HotKey) {
        self.registered = Some(hotkey);
        self.live.id.store(hotkey.id(), Ordering::SeqCst);
    }
}
