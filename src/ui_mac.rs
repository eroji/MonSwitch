//! The macOS settings window, the menu bar item and the `NSApplication` loop
//! that drives both.
//!
//! The mirror of `ui_win`: the same controls, the same wording and the same
//! rules about what may run on which thread. The thread that owns everything the
//! user can touch is the main thread, because AppKit is main-thread only, and the
//! loop that serves both the window and the menu bar item is
//! `NSApplication::run` - the same reason Windows has one `GetMessage` loop for
//! the dialog and the tray icon.
//!
//! The window is meant to be closed most of the time and the menu bar item is the
//! only way back in, but closing this one is the end of the process: the red button
//! asks "Quit MonSwitch?" and quits, because a close button that only hides a
//! window the user cannot get back from the Dock reads as a broken button. The
//! menu's Quit ends it without asking.
//!
//! There is no status text. Progress is drawn inside the control that is waiting
//! (`reading…` as the monitor popup's only item, `could not read` when the
//! monitor list failed) and anything the user has to act on is an alert, because
//! a window this small is looked at, not read. The target combo is the one
//! exception: whatever a read brings back or fails to bring back, that field
//! stays a number the user can pick or type, and its bad news goes to the log.
//!
//! DDC/CI is why there are job threads here too: a VCP read or write can block
//! for a second on a panel that has stopped answering and tens of seconds on one
//! that has gone to sleep, so no `ddc::` call ever runs on the main thread. A
//! worker drops its result in a shared queue and a repeating timer moves it into
//! the controls.
//!
//! The desk is read once. This window used to start two jobs when it opened, one
//! for the monitor popup and one for the input fields, and each of them enumerated
//! the desk and read every panel's capability string - two sweeps of the desk, in
//! series behind the one hardware lock, before the first switch had landed, and a
//! third when the hotkey's first press found its cache empty. `read_desk` is the
//! single sweep that answers both controls, and the panel it picked goes straight
//! to the hotkey.

use crate::{ddc, hotkey, log, parse_num};
use anyhow::{Result, anyhow};
use monswitch::config::{self, Config, LoadStatus};
use monswitch::keycombo::KeyCombo;
use monswitch::vesa;
use objc2::rc::{Retained, Weak};
use objc2::runtime::{AnyObject, ProtocolObject, Sel};
use objc2::{DefinedClass, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSAlert, NSAlertFirstButtonReturn, NSAlertStyle, NSApplication, NSApplicationActivationPolicy,
    NSApplicationDelegate, NSBackingStoreType, NSBezelStyle, NSBezierPath, NSButton, NSColor,
    NSComboBox, NSControlStateValueOff, NSControlStateValueOn, NSEvent, NSEventModifierFlags,
    NSFont, NSImage, NSLayoutAttribute, NSMenu, NSMenuItem, NSPopUpButton, NSStackView,
    NSStatusBar, NSStatusItem, NSTextField, NSTextFieldBezelStyle,
    NSUserInterfaceLayoutOrientation, NSVariableStatusItemLength, NSView, NSWindow, NSWindowButton,
    NSWindowDelegate, NSWindowStyleMask,
};
use objc2_foundation::{
    MainThreadMarker, NSDistributedNotificationCenter, NSEdgeInsets, NSNotification, NSObject,
    NSObjectProtocol, NSPoint, NSRect, NSRunLoop, NSRunLoopCommonModes, NSSize, NSString, NSTimer,
};
use std::cell::{Cell, OnceCell, RefCell};
use std::ffi::c_int;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

/// What a control says while its read is in flight, and what the monitor popup
/// says when its read came back with nothing. There is no status line to write
/// either of them in, so the control that owes the user an answer is the one
/// that carries the news, and a failed monitor list says so in the popup it
/// could not fill rather than in an alert the user would have to dismiss before
/// seeing anything. The target combo never says `could not read`: its field is
/// the one the user has to be able to type a number into whatever the read
/// did or did not bring back, so an input read that failed says so in the log
/// and leaves the field as it stands.
///
/// The target control names what it is waiting for: the capability read behind it
/// retries up to three times, so on a flaky panel the wait for the input list runs
/// to seconds, and plain `reading…` on both controls at once says nothing about
/// which of them the user is looking at.
const READING: &str = "reading\u{2026}";
const READING_INPUTS: &str = "reading inputs\u{2026}";
const COULD_NOT_READ: &str = "could not read";

/// Window title, menu bar tooltip, the title of the menu bar menu and the title of
/// every alert this file puts up.
const APP_TITLE: &str = "MonSwitch";

/// The `NSDistributedNotificationCenter` name a second launch uses to ask the
/// running instance, in another process, to show its window. Reverse-DNS on
/// purpose: this name is shared with every other app in the login session.
const SHOW_NOTIFICATION: &str = "io.dotslash.monswitch.show-settings";

/// The launchd job's label, which with `.plist` on the end is also the file that
/// holds it under `~/Library/LaunchAgents`. Reverse-DNS on purpose: labels are
/// shared with every agent in this login session, and this one is this app's. The
/// directory and the two keys the agent sets are the ones the README's "Start at
/// login" section documents, so the checkbox and a hand-written file describe the
/// same job - the section should name this label and path once, so the two cannot
/// drift.
const AGENT_LABEL: &str = "io.dotslash.monswitch";

/// Width of everything wide in the window: the monitor popup, the target combo and
/// the capture field. Fixed rather than derived, because the monitor names DDC/CI
/// reports are as long as they like, and a window that changes width when the panel
/// answers is a window whose buttons move. The window is this plus the two side
/// insets and nothing else: the stack view is the content view, so its
/// `fittingSize` is the window's, and there is no spare room to the right.
const CONTENT_WIDTH: f64 = 380.0;

/// The window stack's padding and the gap between its rows. Both are what the
/// layout was shrunk to: the rows are the whole window now that nothing reserves
/// space for a status block under them.
const EDGE_INSET: f64 = 12.0;
const ROW_SPACING: f64 = 8.0;

/// The caption column and the gaps inside a row.
const CAPTION_WIDTH: f64 = 78.0;
const CAPTION_GAP: f64 = 8.0;

/// A control that sits in a caption row: the row is what shares the window's
/// width, so the control gets what is left of it after the caption.
const CONTROL_WIDTH: f64 = CONTENT_WIDTH - CAPTION_WIDTH - CAPTION_GAP;
const FIELD_SPACING: f64 = 8.0;

/// Secondary text: the two hints.
const SMALL_FONT: f64 = 11.0;

/// How often the job queue is drained on the main thread.
///
/// ponytail: a 10 Hz poll of a mutex that is empty almost always, rather than
/// `dispatch_async_f` with a boxed result. It costs one lock every hundred
/// milliseconds, and in exchange nothing here hands AppKit a raw pointer it has
/// to free: the queue is a `Vec<JobResult>`, not a `Vec<*mut c_void>`, and the
/// main-queue API never appears in this file. Upgrade to `dispatch_async_f` if the
/// wakeups ever show up in a power trace.
const DRAIN_SECONDS: f64 = 0.1;

/// Side of the menu bar glyph. The bar is taller and AppKit centres the image, so
/// this is the visible box, not the clickable one.
const ICON_SIZE: f64 = 18.0;

/// `flock(2)` operations, spelled out instead of taking a `libc` dependency for
/// one call. These two have not changed since BSD FFS shipped.
const LOCK_EX: c_int = 2;
const LOCK_NB: c_int = 4;

/// `errno` for "someone else holds it". macOS has `EWOULDBLOCK` and `EAGAIN` as
/// the same number.
const EWOULDBLOCK: i32 = 35;

unsafe extern "C" {
    /// `flock(2)` from libSystem, which every macOS process links anyway.
    fn flock(fd: c_int, operation: c_int) -> c_int;
}

/// What a finished job brought back. The `String` errors are formatted with
/// `{:#}` by the worker, because the main thread must be able to show a DDC
/// failure without knowing anything about the layer that produced it.
enum JobResult {
    /// The current input and the declared input list of one monitor.
    Targets(Result<ddc::Targets, String>),
    /// The one sweep of the desk: every monitor's line for the popup, and the
    /// chosen monitor's readings with the panel position the hotkey caches.
    Desk(Result<ddc::Desk, String>),
    /// "Switch now" wrote, or failed to write, the configured input. The `Ok`
    /// value is the panel the write landed on, in the same words `list` prints.
    Applied(Result<String, String>),
}

/// Everything the window owns. One of these, in a `RefCell`, reached through the
/// application delegate's ivars: there is no global, so a second window cannot
/// exist by accident and no callback can hold a stale reference.
///
/// The `RefCell` is how objc2 says "mutate from `&self`": an Objective-C method
/// is handed `&self`, never `&mut self`, so the mutability has to be interior.
/// Nothing borrows across a call that pumps messages - the alerts ask their
/// question after the borrow is over, which is the only way a modal loop can be
/// entered from here - so a borrow can never be re-entered.
struct State {
    /// The live hotkey registration. Created before the window: the UI can only
    /// offer what the controller can honour.
    hotkeys: hotkey::HotkeyController,
    /// What the controls stand for, including a monitor chosen but not saved.
    cfg: Config,
    /// What is on disk and registered: the state a failed save rolls back to.
    saved_cfg: Config,
    /// The monitor popup's items, index for index.
    displays: Vec<ddc::DisplayEntry>,
    /// The last read of the monitor the popup names.
    targets: ddc::Targets,
    /// The one sweep of the desk this process has done, once it has answered. The
    /// controls are filled from here and from the job that brings it through the
    /// same `apply_desk`, so a sweep that finished before the window had a popup to
    /// fill is not a sweep the window pays for again.
    desk: Option<ddc::Desk>,
    /// Is that sweep in flight? Two at once is the mistake this change exists not
    /// to make: the sweep the launch began and the one a window shown a moment later
    /// would queue behind it, both reading every panel's capability string. A window
    /// opened once the first has answered does read again - that is what showing it
    /// is for, something was just plugged in - and its result replaces this.
    desk_reading: bool,
    /// A combo the user captured and has not saved yet.
    capture: Option<KeyCombo>,
    /// Results waiting for the main thread. A queue rather than a one-slot cell
    /// because a sweep and a target read legitimately overlap (another monitor
    /// picked while a refresh is in flight), and one slot would let the second
    /// overwrite the first before anyone looked at either.
    jobs: Arc<Mutex<Vec<JobResult>>>,
}

/// The window's controls, so a job's result can be pushed into the one it belongs
/// to. Filled once, in `applicationDidFinishLaunching:`, which is the only point
/// at which a window may be built.
struct Ivars {
    state: RefCell<State>,
    /// Built once, at launch. The menu bar item's Settings… shows it and a plain
    /// launch shows it on its own; closing it ends the process, so this reference
    /// lives as long as the app does and `Retained` is what keeps it addressable.
    window: OnceCell<Retained<NSWindow>>,
    /// Held for the life of the process: dropping the item removes the icon.
    status_item: OnceCell<Retained<NSStatusItem>>,
    monitors: OnceCell<Retained<NSPopUpButton>>,
    current: OnceCell<Retained<NSTextField>>,
    /// The input to switch to: a list to pick from and a field to type in.
    targets: OnceCell<Retained<NSComboBox>>,
    /// The target combo's items, index for index, so a selection is a value
    /// without reading the item's own label back as text.
    target_values: RefCell<Vec<u16>>,
    capture: OnceCell<Retained<CaptureField>>,
    /// Tick means "this binary has a LaunchAgent", which Save is what makes true.
    /// The Windows dialog's control of the same job is `IDC_AUTOSTART`, 1011.
    autostart: OnceCell<Retained<NSButton>>,
    /// Show the window as soon as it is built: a plain launch asks for that, and a
    /// setup the app cannot run without needs the user whatever started it.
    show_at_launch: Cell<bool>,
    /// Why the hotkey does not work yet, in the words an alert says out loud.
    /// Empty means the app came up healthy. There is no status label left to put
    /// this in the window with, so `build` shows it as a dialog instead.
    startup_note: RefCell<String>,
}

define_class!(
    // SAFETY:
    // - The superclass NSObject has no subclassing requirements.
    // - `App` is main-thread only, which is what makes the `RefCell`/`OnceCell`
    //   ivars sound: they are only ever touched from the thread that owns them.
    #[unsafe(super = NSObject)]
    #[thread_kind = MainThreadOnly]
    // The runtime name is prefixed: a bare "App" would collide with anything
    // else in the process that happens to use it.
    #[name = "MonswitchApp"]
    #[ivars = Ivars]
    struct App;

    // SAFETY: `NSObjectProtocol` has no safety requirements.
    unsafe impl NSObjectProtocol for App {}

    // SAFETY: both methods have the signatures the protocol declares, and both
    // are optional ones.
    unsafe impl NSApplicationDelegate for App {
        /// The window, the menu bar item and the timer are built here: before
        /// this there is no run loop for any of them to live in.
        #[unsafe(method(applicationDidFinishLaunching:))]
        fn did_finish_launching(&self, _notification: &NSNotification) {
            self.build();
        }

        /// A menu bar app with no open window is the normal state, and the close
        /// that ends the app has already called `terminate:` by then. Answering
        /// `false` keeps the last word with the app rather than with AppKit's
        /// default, so a close that gets through without an answer still leaves the
        /// hotkey registered.
        #[unsafe(method(applicationShouldTerminateAfterLastWindowClosed:))]
        fn terminates_after_last_window_closed(&self, _app: &NSApplication) -> bool {
            false
        }
    }

    // SAFETY: `windowShouldClose:` has the signature the protocol declares, and
    // it is an optional one.
    unsafe impl NSWindowDelegate for App {
        /// The red button is the window's way out, so it is: it asks, and a yes
        /// ends the process. Answering `false` keeps the window for the Cancel
        /// case, which is also what stops AppKit closing a window this object holds
        /// a `Retained` to. Nothing here merely hides: macOS puts no Close button
        /// on a window like this one, and a red button that only hides a window the
        /// user cannot reopen from the Dock is the button that does nothing.
        ///
        /// There is no `windowShouldMiniaturize:` next to this, and none to
        /// write: `NSWindowDelegate` has no "should" variant of minimising at all
        /// (only `windowWillMiniaturize:` and friends, every one of them too late
        /// to say no), so a method by that name is simply never called. The
        /// yellow button is intercepted where AppKit actually asks, in
        /// [`HiddenWindow`]`'s` `miniaturize:` override.
        #[unsafe(method(windowShouldClose:))]
        fn window_should_close(&self, _window: &NSWindow) -> bool {
            // No early `return`: the macro converts the trailing expression to
            // AppKit's `BOOL`, and a `return false;` in the body is a plain `bool`.
            if self.ask_quit() {
                log("quitting from the window's close button");
                NSApplication::sharedApplication(self.mtm()).terminate(None);
                true
            } else {
                false
            }
        }
    }

    // The control actions. Each is wired by selector from the control that sends
    // it, so AppKit calls them as ordinary messages to `self`.
    impl App {
        /// The monitor popup: another monitor is another input list.
        #[unsafe(method(monitorChanged:))]
        fn monitor_changed(&self, popup: &NSPopUpButton) {
            let mut state = self.ivars().state.borrow_mut();
            let index = popup.indexOfSelectedItem();
            // No AppKit call below pumps messages, so this borrow cannot be
            // re-entered while it is held.
            if let Some(entry) = (index >= 0).then(|| state.displays.get(index as usize)).flatten()
            {
                // `None` is a real choice: the panels here cannot be told apart
                // by name, so the config saves nothing and `find_monitor` probes.
                state.cfg.monitor = entry.pattern.clone();
            }
            self.read_targets(&mut state);
        }

        #[unsafe(method(save:))]
        fn save_clicked(&self, _sender: &NSButton) {
            // `save` hands back the failure to report and nothing else: the borrow
            // of `State` has to be over before an alert runs its modal loop.
            let problem = self.save();
            self.report(problem);
        }

        #[unsafe(method(reset:))]
        fn reset_clicked(&self, _sender: &NSButton) {
            // Asked before `State` is borrowed at all: the alert runs its own
            // modal loop, and a borrow held across that could be re-entered by the
            // drain timer firing.
            if self.ask_reset() {
                let problem = self.reset();
                self.report(problem);
            }
        }

        #[unsafe(method(showSettings:))]
        fn show_settings(&self, _sender: &AnyObject) {
            self.show_window();
        }

        #[unsafe(method(switchNow:))]
        fn switch_now_clicked(&self, _sender: &AnyObject) {
            let problem = self.switch_now();
            self.report(problem);
        }

        /// The way out of the process that does not ask first, which is why it is
        /// the entry that says plainly what it is about to do.
        #[unsafe(method(quitMonswitch:))]
        fn quit(&self, _sender: &AnyObject) {
            log("quitting from the menu bar menu");
            NSApplication::sharedApplication(self.mtm()).terminate(None);
        }

        /// Take everything the workers left behind and push it into the controls.
        /// The whole queue goes at once, so a sweep and a target read finishing
        /// together both reach the screen instead of the next tick finding one.
        #[unsafe(method(drainJobs:))]
        fn drain_jobs(&self, _timer: &NSTimer) {
            // The temporary borrow ends with this statement, so the mutable one
            // below cannot overlap it.
            let taken = std::mem::take(
                &mut *self
                    .ivars()
                    .state
                    .borrow()
                    .jobs
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()),
            );
            if taken.is_empty() {
                return;
            }
            let problem = {
                let mut state = self.ivars().state.borrow_mut();
                let mut problem = None;
                for job in taken {
                    match job {
                        JobResult::Desk(Ok(desk)) => {
                            // The sweep is the app's now: a later window build can
                            // fill itself from here, and `apply_desk` has already
                            // seeded the hotkey from the panel it picked.
                            state.desk_reading = false;
                            self.apply_desk(&mut state, &desk);
                            state.desk = Some(desk);
                        }
                        JobResult::Desk(Err(e)) => {
                            // Not a desk that could not be chosen between - a desk
                            // that was not read at all. The popup says so, and the
                            // target combo goes back to the empty-but-editable state
                            // it had, because there is no panel to have read
                            // anything about.
                            state.desk_reading = false;
                            log(&format!("could not read the monitors: {e}"));
                            self.mark_monitors(COULD_NOT_READ);
                            self.fill_targets(&mut state);
                        }
                        JobResult::Targets(Ok(targets)) => {
                            state.targets = targets;
                            self.fill_targets(&mut state);
                        }
                        JobResult::Applied(Ok(panel)) => {
                            // The panel, in the log, because a line in a window the
                            // user may not even have open is no use an hour later,
                            // and because two identical panels otherwise log the
                            // same sentence.
                            let value = state.saved_cfg.target_input;
                            log(&format!(
                                "switched input to {target} on {panel}",
                                target = vesa::describe(value),
                            ));
                        }
                        // A failed read is not an alert: a window that is only
                        // trying to show itself must not be interrupted, and an
                        // alert cannot say which control the news belongs to. The
                        // popup already carries the desk's failure above; the
                        // failed input read keeps only the log half - the target
                        // field stays the number the user reads and edits, and
                        // `fill_targets` takes the in-flight row back out of its
                        // list without touching the text.
                        JobResult::Targets(Err(e)) => {
                            log(&format!("could not read the monitor: {e}"));
                            self.fill_targets(&mut state);
                        }
                        // A switch is an answer to something the user asked for, and
                        // the window may be closed while it is in flight, so it has
                        // to be an alert.
                        JobResult::Applied(Err(e)) => problem = Some(format!("switch failed: {e}")),
                    }
                }
                problem
            };
            self.report(problem);
        }

        /// A second launch asked this, the running instance, to show its window.
        #[unsafe(method(showRequested:))]
        fn show_requested(&self, _notification: &NSNotification) {
            self.show_window();
        }
    }
);

// The settings window, with the yellow button rewired.
//
// AppKit gives no delegate hook for "the user is about to minimise this":
// `NSWindowDelegate` has `windowWillMiniaturize:` and friends, all of them too
// late to say no, and no "should" variant at all. The one place the press can
// be refused is `NSWindow`'s own `miniaturize:`, so this subclass replaces that
// method and nothing else.
//
// Why it has to be refused: this is an accessory app with no Dock tile, so a
// real minimisation genies the window into a Dock that is not there and leaves
// it unreachable by anything but the menu bar item. `orderOut:` is the honest
// equivalent of the Windows build's minimise-to-tray, and Settings… in the menu
// brings the window straight back - the same round trip, with the hide named
// after what it actually is.
//
// Everything else about a window is untouched: same style mask, same delegate
// for `windowShouldClose:`, same content view, same buttons.
define_class!(
    // SAFETY:
    // - `NSWindow` is main-thread only and this subclass stays on that thread
    //   with it.
    // - No ivars, so the superclass's teardown has nothing of ours to depend on.
    #[unsafe(super = NSWindow)]
    #[thread_kind = MainThreadOnly]
    // Prefixed like the app's and the capture field's: a bare "Window" would
    // collide with anything else in the process that happens to use it.
    #[name = "MonswitchWindow"]
    struct HiddenWindow;

    // SAFETY: `NSObjectProtocol` has no safety requirements.
    unsafe impl NSObjectProtocol for HiddenWindow {}

    impl HiddenWindow {
        /// Take the window off screen and stop there. `miniaturize:` returns
        /// `void`, so there is no answer to give AppKit, and the superclass's
        /// implementation is deliberately not reached: that is the one that
        /// starts the genie animation and parks the window in the Dock, which
        /// is the thing this app cannot undo from an accessory process.
        #[unsafe(method(miniaturize:))]
        fn hide_instead_of_minimising(&self, _sender: Option<&AnyObject>) {
            // `orderOut:` takes a nil sender: nothing is being sent back, the
            // window is just being taken out of the screen order. No animation,
            // no Dock entry, and `makeKeyAndOrderFront:` shows it again as it
            // was, which is what the menu's Settings… does.
            self.orderOut(None);
        }
    }
);

// The hotkey capture control: a bordered, read-only text field that takes the
// keyboard while it is focused.
//
// `NSTextField` rather than a bare `NSView` because the field already draws the
// bezel and the value, which is the same picture the Windows read-only edit
// gives, and because "the text in the box is the combo" survives a font change on
// either platform. Being first responder *is* the capture state: entering it
// unregisters the live hotkey, leaving it puts the old one back.
define_class!(
    // SAFETY:
    // - `NSTextField` is main-thread only and this subclass stays on that thread
    //   with it.
    // - The ivars are a single weak reference, so the superclass's teardown has
    //   nothing of ours to depend on.
    #[unsafe(super = NSTextField)]
    #[thread_kind = MainThreadOnly]
    #[name = "MonswitchCaptureField"]
    #[ivars = Weak<App>]
    struct CaptureField;

    // SAFETY: `NSObjectProtocol` has no safety requirements.
    unsafe impl NSObjectProtocol for CaptureField {}

    impl CaptureField {
        /// A read-only field refuses the keyboard by default; taking it is the
        /// whole point of this control.
        #[unsafe(method(acceptsFirstResponder))]
        fn accepts_first_responder(&self) -> bool {
            true
        }

        #[unsafe(method(becomeFirstResponder))]
        fn become_first_responder(&self) -> bool {
            // The registration goes first: pressing the new keys while the old
            // combo is live would switch the monitor mid-capture and move the
            // keyboard to the other machine before the field saw a single key.
            if let Some(app) = self.ivars().load() {
                app.capture_began();
            }
            // The accent colour is the "I am listening" signal: a field that looks
            // unchanged gives no hint that its keys now mean something else.
            self.setTextColor(Some(&NSColor::controlAccentColor()));
            // SAFETY: `becomeFirstResponder` takes no argument and returns BOOL.
            unsafe { msg_send![super(self), becomeFirstResponder] }
        }

        #[unsafe(method(resignFirstResponder))]
        fn resign_first_responder(&self) -> bool {
            // SAFETY: `resignFirstResponder` takes no argument and returns BOOL.
            let resigned: bool = unsafe { msg_send![super(self), resignFirstResponder] };
            if resigned {
                // Reaching the end of a capture is any way out of the field:
                // another control, Save, or closing the window.
                self.setTextColor(Some(&NSColor::labelColor()));
                if let Some(app) = self.ivars().load() {
                    app.capture_ended();
                }
            }
            resigned
        }

        /// Clicking the field is how capture starts, and a non-editable field
        /// would pass the click up the responder chain without ever taking the
        /// keyboard. The superclass's own mouse tracking is deliberately not
        /// reached: it would start editing or fire a control action.
        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, _event: &NSEvent) {
            if let Some(window) = self.window() {
                window.makeFirstResponder(Some(self));
            }
        }

        #[unsafe(method(keyDown:))]
        fn key_down(&self, event: &NSEvent) {
            let Some(app) = self.ivars().load() else {
                return;
            };
            let modifiers = held_modifiers(event);
            // Escape cancels: it keeps the combo that is on disk, so it is the one
            // key that changes nothing.
            if event.keyCode() == ESCAPE_CODE {
                app.capture_cancelled();
                return;
            }
            // A bare Tab is the way out of the field, because a capture box you can
            // only leave with a mouse is a trap. Tab with a modifier still records:
            // that is a usable combo.
            if event.keyCode() == TAB_CODE && modifiers.is_empty() {
                if let Some(window) = self.window() {
                    window.selectNextKeyView(Some(self));
                }
                return;
            }
            match key_combo(event, modifiers) {
                // A global hotkey with no modifier steals that key from every
                // window on the desktop, including the one being typed in, so a
                // named key is only a combo once something is held with it.
                Some(_) if modifiers.is_empty() => app.capture_needs_modifier(),
                Some(combo) => app.capture_recorded(combo),
                // Silence here would look like a dead field: a modifier on its own
                // is still on the way to a combo, but the numpad, the media keys
                // and the IME keys never will be, and those get told so.
                None if is_modifier(event.keyCode()) => {}
                None => app.capture_unknown_key(),
            }
            // Everything is swallowed, so a bare modifier cannot put a character in
            // the field and Return cannot press Save by mistake.
        }
    }
);

/// macOS virtual key codes. The hotkey layer registers by scancode, so the
/// capture records by scancode too: the character an event carries changes with
/// the layout and with Option held, and a combo that lands on a different key on a
/// different keyboard is not a combo the user can repeat.
const TAB_CODE: u16 = 48;
const ESCAPE_CODE: u16 = 53;
const SPACE_CODE: u16 = 49;
const RETURN_CODE: u16 = 36;
const DELETE_CODE: u16 = 51;
const FORWARD_DELETE_CODE: u16 = 117;
const CAPS_LOCK_CODE: u16 = 57;
const COMMAND_CODE: u16 = 55;
const RIGHT_COMMAND_CODE: u16 = 54;
const SHIFT_CODE: u16 = 56;
const RIGHT_SHIFT_CODE: u16 = 60;
const OPTION_CODE: u16 = 58;
const RIGHT_OPTION_CODE: u16 = 61;
const CONTROL_CODE: u16 = 59;
const RIGHT_CONTROL_CODE: u16 = 62;
const FUNCTION_CODE: u16 = 63;

/// The four modifiers a combo can hold, from the event's flag bits. The
/// `Device*` flags are left out: they say which side of the keyboard went down,
/// and `global-hotkey` registers one id for either side - exactly as it does for
/// the two Windows keys on Windows.
fn held_modifiers(event: &NSEvent) -> NSEventModifierFlags {
    event.modifierFlags().intersection(
        NSEventModifierFlags::Control
            | NSEventModifierFlags::Option
            | NSEventModifierFlags::Shift
            | NSEventModifierFlags::Command,
    )
}

/// Virtual key code as the W3C `code` the config and `global-hotkey` speak, or
/// `None` when the key cannot be the main key of a combo.
///
/// This is the reverse of the table `global-hotkey`'s macOS backend forwards, so
/// every name returned here is a name `HotKey::from_str` resolves and
/// `RegisterEventHotKey` accepts, and every key that would be refused after the
/// user had already pressed Save is refused here instead. Letters, digits and
/// punctuation are position-based, which is also how the hotkey is registered.
fn key_name(code: u16) -> Option<&'static str> {
    let name = match code {
        0x00 => "KeyA",
        0x01 => "KeyS",
        0x02 => "KeyD",
        0x03 => "KeyF",
        0x04 => "KeyH",
        0x05 => "KeyG",
        0x06 => "KeyZ",
        0x07 => "KeyX",
        0x08 => "KeyC",
        0x09 => "KeyV",
        0x0A => "IntlBackslash",
        0x0B => "KeyB",
        0x0C => "KeyQ",
        0x0D => "KeyW",
        0x0E => "KeyE",
        0x0F => "KeyR",
        0x10 => "KeyY",
        0x11 => "KeyT",
        0x12 => "Digit1",
        0x13 => "Digit2",
        0x14 => "Digit3",
        0x15 => "Digit4",
        0x16 => "Digit6",
        0x17 => "Digit5",
        0x18 => "Equal",
        0x19 => "Digit9",
        0x1A => "Digit7",
        0x1B => "Minus",
        0x1C => "Digit8",
        0x1D => "Digit0",
        0x1E => "BracketRight",
        0x1F => "KeyO",
        0x20 => "KeyU",
        0x21 => "BracketLeft",
        0x22 => "KeyI",
        0x23 => "KeyP",
        RETURN_CODE => "Enter",
        0x25 => "KeyL",
        0x26 => "KeyJ",
        0x27 => "Quote",
        0x28 => "KeyK",
        0x29 => "Semicolon",
        0x2A => "Backslash",
        0x2B => "Comma",
        0x2C => "Slash",
        0x2D => "KeyN",
        0x2E => "KeyM",
        0x2F => "Period",
        TAB_CODE => "Tab",
        SPACE_CODE => "Space",
        0x32 => "Backquote",
        DELETE_CODE => "Backspace",
        ESCAPE_CODE => "Escape",
        CAPS_LOCK_CODE => "CapsLock",
        0x40 => "F17",
        0x41 => "NumpadDecimal",
        0x43 => "NumpadMultiply",
        0x45 => "NumpadAdd",
        0x46 => "PrintScreen",
        0x47 => "NumLock",
        0x48 => "AudioVolumeUp",
        0x49 => "AudioVolumeDown",
        0x4A => "AudioVolumeMute",
        0x4B => "NumpadDivide",
        0x4C => "NumpadEnter",
        0x4E => "NumpadSubtract",
        0x4F => "F18",
        0x50 => "F19",
        0x51 => "NumpadEqual",
        0x52 => "Numpad0",
        0x53 => "Numpad1",
        0x54 => "Numpad2",
        0x55 => "Numpad3",
        0x56 => "Numpad4",
        0x57 => "Numpad5",
        0x58 => "Numpad6",
        0x59 => "Numpad7",
        0x5A => "F20",
        0x5B => "Numpad8",
        0x5C => "Numpad9",
        0x5D => "IntlYen",
        0x5E => "IntlRo",
        0x5F => "NumpadComma",
        0x60 => "F5",
        0x61 => "F6",
        0x62 => "F7",
        0x63 => "F3",
        0x64 => "F8",
        0x65 => "F9",
        0x66 => "Lang2",
        0x67 => "F11",
        0x68 => "Lang1",
        0x69 => "F13",
        0x6A => "F16",
        0x6B => "F14",
        0x6D => "F10",
        0x6F => "F12",
        0x71 => "F15",
        // Help and Insert are the same key on a Mac keyboard, and
        // `global-hotkey` maps both codes here.
        0x72 => "Insert",
        0x73 => "Home",
        0x74 => "PageUp",
        FORWARD_DELETE_CODE => "Delete",
        0x76 => "F4",
        0x77 => "End",
        0x78 => "F2",
        0x79 => "PageDown",
        0x7A => "F1",
        0x7B => "ArrowLeft",
        0x7C => "ArrowRight",
        0x7D => "ArrowDown",
        0x7E => "ArrowUp",
        // Modifiers, the function key, and anything the keyboard reports that has
        // no position on a Mac ANSI layout land in `None`: no combo worth
        // registering can end with them.
        _ => return None,
    };
    Some(name)
}

/// The combo typed just now: modifiers from the event's flag bits, the main key
/// from its virtual key code. `None` for a bare modifier press, which is a key on
/// the way to a combo rather than one, and for any key with no name in the
/// config's syntax.
fn key_combo(event: &NSEvent, modifiers: NSEventModifierFlags) -> Option<KeyCombo> {
    Some(KeyCombo {
        ctrl: modifiers.contains(NSEventModifierFlags::Control),
        alt: modifiers.contains(NSEventModifierFlags::Option),
        shift: modifiers.contains(NSEventModifierFlags::Shift),
        // Command is the modifier `super`/`meta` means on macOS, and it is the one
        // `global-hotkey` registers as `META`.
        meta: modifiers.contains(NSEventModifierFlags::Command),
        key: key_name(event.keyCode())?.to_string(),
    })
}

/// Control, Option, Shift, Command, Caps Lock and Fn, either side of the
/// keyboard: one of these is a key on the way to a combo rather than one that can
/// never be part of it, which is the difference between waiting quietly and
/// reporting a dead field.
fn is_modifier(code: u16) -> bool {
    matches!(
        code,
        COMMAND_CODE
            | RIGHT_COMMAND_CODE
            | SHIFT_CODE
            | RIGHT_SHIFT_CODE
            | OPTION_CODE
            | RIGHT_OPTION_CODE
            | CONTROL_CODE
            | RIGHT_CONTROL_CODE
            | FUNCTION_CODE
            | CAPS_LOCK_CODE
    )
}

impl CaptureField {
    /// A field that can talk back to the app that owns it. The reference is weak:
    /// the app owns the field, and a strong way back would be a cycle nothing
    /// breaks - on quit that is a leak rather than a bug, but a needless one all
    /// the same.
    fn new(mtm: MainThreadMarker, app: &App) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(Weak::new(app));
        // SAFETY: `initWithFrame:` is the designated initialiser, and the frame is
        // a placeholder: the stack view sizes and moves the field, and a zero
        // origin before that is normal.
        unsafe {
            msg_send![super(this), initWithFrame: NSRect::new(
                NSPoint::new(0.0, 0.0),
                NSSize::new(CONTENT_WIDTH, 22.0)
            )]
        }
    }

    /// The bezel of a read-only edit and nothing else about a text field: it is
    /// not editable, so the only way its text changes is `App::fill_hotkey`. The
    /// dash is what an unread config shows before the first read answers.
    fn configure(&self) {
        self.setBezeled(true);
        self.setEditable(false);
        self.setSelectable(false);
        self.setBezelStyle(NSTextFieldBezelStyle::SquareBezel);
        self.setToolTip(Some(&ns_str(&format!(
            "Click, then press the combo you want {APP_TITLE} to answer to."
        ))));
        self.setStringValue(&ns_str("\u{2014}"));
        fixed_width(self, CONTROL_WIDTH);
        self.setTranslatesAutoresizingMaskIntoConstraints(false);
    }
}

impl App {
    /// One of these, alive for the whole process: `NSApplication` holds its
    /// delegate weakly, so whoever owns the run loop keeps the reference.
    fn new(
        mtm: MainThreadMarker,
        state: State,
        show_at_launch: bool,
        startup_note: String,
    ) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(Ivars {
            state: RefCell::new(state),
            window: OnceCell::new(),
            status_item: OnceCell::new(),
            monitors: OnceCell::new(),
            current: OnceCell::new(),
            targets: OnceCell::new(),
            target_values: RefCell::new(Vec::new()),
            capture: OnceCell::new(),
            autostart: OnceCell::new(),
            show_at_launch: Cell::new(show_at_launch),
            startup_note: RefCell::new(startup_note),
        });
        // SAFETY: `init` takes no argument and returns the receiver.
        unsafe { msg_send![super(this), init] }
    }

    /// `applicationDidFinishLaunching:`: build the window and the menu bar item,
    /// show what the config says, then read the monitors. Both reads are jobs, so
    /// the window paints before the first one answers.
    fn build(&self) {
        let mtm = self.mtm();
        let ivars = self.ivars();

        let monitors = popup(mtm);
        // The monitor popup is the one control whose selection means "read
        // again", so it is the one with an action.
        // SAFETY: `monitorChanged:` is a method of `App` that takes the popup as
        // its sender, and the delegate outlives every control in this window.
        unsafe {
            monitors.setTarget(Some(self));
            monitors.setAction(Some(sel!(monitorChanged:)));
        }
        let targets = combo_box(mtm);
        let capture = CaptureField::new(mtm, self);
        capture.configure();
        let current = value_label(mtm);

        let buttons = NSStackView::new(mtm);
        buttons.setOrientation(NSUserInterfaceLayoutOrientation::Horizontal);
        buttons.setSpacing(FIELD_SPACING);
        buttons.setAlignment(NSLayoutAttribute::LastBaseline);
        buttons.setTranslatesAutoresizingMaskIntoConstraints(false);
        buttons.addArrangedSubview(&push_button(mtm, "Reset", sel!(reset:), self));
        // Save is the default button: Return in any field except the capture,
        // which takes the key for itself, means save.
        let save = push_button(mtm, "Save", sel!(save:), self);
        save.setKeyEquivalent(&ns_str("\r"));
        buttons.addArrangedSubview(&save);

        let hint = secondary_label(mtm, "Click the box, press the combo. Esc cancels.");
        fixed_width(&hint, CONTROL_WIDTH);
        let switch_hint = secondary_label(mtm, "Switch now is in the menu bar icon\u{2019}s menu.");
        fixed_width(&switch_hint, CONTENT_WIDTH);

        // The login item: the same job the Windows dialog drives through the
        // registry, here through a LaunchAgent. No target and no action, because
        // nothing in this window writes on a click - the tick is read at Save, on
        // both platforms.
        //
        // SAFETY: no target and no action are passed, so both pointer preconditions
        // are vacuous, and `checkboxWithTitle:target:action:` is the documented way
        // to build this control.
        let autostart = unsafe {
            NSButton::checkboxWithTitle_target_action(&ns_str("Start at login"), None, None, mtm)
        };
        // The box reports what the OS has rather than what this process did last:
        // an agent installed by hand from the README, or by an earlier build, shows
        // up ticked instead of being silently rewritten on the next Save.
        autostart.setState(if agent_installed() {
            NSControlStateValueOn
        } else {
            NSControlStateValueOff
        });
        autostart.setTranslatesAutoresizingMaskIntoConstraints(false);

        let stack = NSStackView::new(mtm);
        stack.setOrientation(NSUserInterfaceLayoutOrientation::Vertical);
        stack.setSpacing(ROW_SPACING);
        stack.setAlignment(NSLayoutAttribute::Leading);
        stack.setEdgeInsets(NSEdgeInsets {
            top: EDGE_INSET,
            left: EDGE_INSET,
            bottom: EDGE_INSET,
            right: EDGE_INSET,
        });
        // The window's order, which is the Windows dialog's: pick the panel, see
        // where it is now, pick where to go, set the key, then the login box, then
        // the buttons as the last row - so the window ends where its controls do.
        stack.addArrangedSubview(&labelled_row(mtm, "Monitor", &monitors));
        stack.addArrangedSubview(&labelled_row(mtm, "Current input", &current));
        stack.addArrangedSubview(&labelled_row(mtm, "Target input", &targets));
        stack.addArrangedSubview(&labelled_row(mtm, "Hotkey", &capture));
        // No caption, but in the caption row all the same: the hint sits under the
        // field it is about, not under the field's name.
        stack.addArrangedSubview(&labelled_row(mtm, "", &hint));
        stack.addArrangedSubview(&switch_hint);
        stack.addArrangedSubview(&autostart);
        stack.addArrangedSubview(&buttons);

        // SAFETY: `initWithContentRect:` is the window's designated initialiser,
        // the rect is a placeholder until `fittingSize` decides the real one, and
        // leaving `Resizable` out of the mask is what stops the content being
        // dragged to a size this layout was not built for. `Miniaturizable` is in
        // so the yellow button is live, and `HiddenWindow` above is what turns
        // the press into a hide; `Closable` is the window's way out:
        // `windowShouldClose:` asks, then quits.
        let window: Retained<HiddenWindow> = unsafe {
            let this = HiddenWindow::alloc(mtm).set_ivars(());
            let frame = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(CONTENT_WIDTH, 200.0));
            let mask = NSWindowStyleMask::Titled
                | NSWindowStyleMask::Closable
                | NSWindowStyleMask::Miniaturizable;
            msg_send![
                super(this),
                initWithContentRect: frame,
                styleMask: mask,
                backing: NSBackingStoreType::Buffered,
                defer: false
            ]
        };
        // SAFETY: required for any window not owned by a window controller: without
        // it, a close AppKit gets to before `terminate:` releases the storage this
        // object holds a `Retained` to, and the next show would use it.
        unsafe { window.setReleasedWhenClosed(false) };
        // Zoom is the dead button here, rather than sitting there greyed: on a
        // window sized to its rows and not resizable there is nothing to zoom
        // to. Minimise stays visible and enabled - the yellow button is what
        // the user reaches for to get the window off screen - and
        // `HiddenWindow::miniaturize:` gives it the behaviour an accessory app
        // can actually honour. The call is main-thread only, like everything
        // AppKit here, and this window was just made on this one.
        if let Some(button) = window.standardWindowButton(NSWindowButton::ZoomButton) {
            button.setHidden(true);
        }
        window.setTitle(&ns_str(APP_TITLE));
        window.setDelegate(Some(ProtocolObject::from_ref(self)));
        window.setContentView(Some(&stack));
        // Sized to its content, then parked. The stack view is the content view, so
        // this is the rows plus their spacing plus one inset on each side: the
        // window is exactly as wide as its widest row and exactly as tall as its
        // last button, with nothing dead to the right of the controls or under them.
        window.setContentSize(stack.fittingSize());
        window.center();

        // The menu bar item is not decoration: the window is meant to be closed
        // most of the time, and without the icon there is no way back into it and
        // no way out of the process.
        let item = NSStatusBar::systemStatusBar().statusItemWithLength(NSVariableStatusItemLength);
        if let Some(button) = item.button(mtm) {
            button.setImage(Some(&monitor_icon()));
            button.setToolTip(Some(&ns_str(APP_TITLE)));
        } else {
            // A status item with no button still has its menu, so the app is
            // usable; that is a line in the log, not a failed start.
            log("no menu bar button: the icon may be missing");
        }
        // Setting the item's menu is what makes a plain click open it: the item
        // then needs no action of its own, and left and right click behave the
        // same way. The title is the app's name: a status-item menu shows no title
        // of its own, but the accessibility tree and anything the system surfaces
        // say MonSwitch rather than an empty string.
        let menu = NSMenu::new(mtm);
        menu.setTitle(&ns_str(APP_TITLE));
        menu.addItem(&menu_item(
            mtm,
            "Settings\u{2026}",
            ",",
            sel!(showSettings:),
            self,
        ));
        menu.addItem(&menu_item(mtm, "Switch now", "", sel!(switchNow:), self));
        // A line over Quit: above it the monitor changes, below it only the
        // process does.
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        menu.addItem(&menu_item(mtm, "Quit", "", sel!(quitMonswitch:), self));
        item.setMenu(Some(&menu));

        // `into_super`: the window is an `NSWindow` as far as everything else in
        // this file is concerned; the subclass exists for one method.
        let _ = ivars.window.set(window.into_super());
        let _ = ivars.status_item.set(item);
        let _ = ivars.monitors.set(monitors);
        let _ = ivars.current.set(current);
        let _ = ivars.targets.set(targets);
        let _ = ivars.capture.set(capture);
        let _ = ivars.autostart.set(autostart);

        // Every hundred milliseconds for the life of the process: the queue is
        // empty unless a read is in flight, and a timer restarted per job would be
        // one more piece of state to get wrong. Added to the common modes so it
        // also runs while a popup menu is open or the window is being dragged,
        // which is exactly when a monitor that finally answers should reach the
        // screen.
        //
        // SAFETY: `self` implements `drainJobs:` with the `NSTimer` argument
        // AppKit passes. The timer retains its target, so the delegate is alive by
        // the time it fires; the run loop holds the timer.
        let timer = unsafe {
            NSTimer::scheduledTimerWithTimeInterval_target_selector_userInfo_repeats(
                DRAIN_SECONDS,
                self,
                sel!(drainJobs:),
                None,
                true,
            )
        };
        // SAFETY: the timer and the common-mode string are both live, and this
        // runs on the thread whose run loop is about to pump.
        unsafe { NSRunLoop::currentRunLoop().addTimer_forMode(&timer, NSRunLoopCommonModes) };

        // The receiving half of the single-instance handshake: this is the process
        // that already holds the lock and the hotkey, and the one being asked to
        // show itself.
        let center = NSDistributedNotificationCenter::defaultCenter();
        // SAFETY: `self` implements `showRequested:` with the argument type AppKit
        // passes, and the name is the constant the other launch posts.
        unsafe {
            center.addObserver_selector_name_object(
                self,
                sel!(showRequested:),
                Some(&ns_str(SHOW_NOTIFICATION)),
                None,
            )
        };

        {
            let mut state = ivars.state.borrow_mut();
            self.fill_hotkey(&mut state);
            // Nothing is shown for the target yet: with no read in hand there is no
            // list to fill and no number this app can claim about the panel, so the
            // field is empty and carries its placeholder, and the current input says
            // unknown. A monitor that never answers leaves exactly that behind, which
            // is the window admitting it did not read anything. The monitor popup is
            // left empty on purpose for the same reason - its entries are what the
            // read is for.
            self.fill_targets(&mut state);
            // The one sweep of the desk, started by every launch whether or not this
            // one shows a window: a `--tray` start has to have the hotkey's cache
            // seeded before the first press, and the popup and the input fields are
            // filled from the same answer whenever it lands. A sweep that has already
            // answered fills these controls instead of being asked again, and one
            // still in flight is waited for - `read_desk` will not start a second.
            match state.desk.take() {
                Some(desk) => {
                    self.apply_desk(&mut state, &desk);
                    state.desk = Some(desk);
                }
                None => self.read_desk(&mut state),
            }
        }

        // The window opens on a plain launch, and on a start whose config or hotkey
        // needs the user; `run` has worked out which this is. It is put on screen
        // directly rather than through `show_window`, because the sweep started above
        // is this launch's read: opening a window is not a reason to ask every panel
        // the same questions twice before the first answer has arrived.
        if ivars.show_at_launch.get() {
            self.order_front();
        }

        // Why the key does not work yet, in an alert: there is no status label left
        // to say it in, and a first run that opened a silent window on an empty
        // config told the user nothing.
        let note = ivars.startup_note.borrow().clone();
        if !note.is_empty() {
            self.alert(&note);
        }
    }

    /// An alert the user has to act on, titled with the app: a save that failed, a
    /// hotkey another app owns, a reset that could not be written. The window has no
    /// room to say any of them, and a thing the user clicked that did not happen
    /// cannot be left to the log file. The same words go to the log, because an
    /// alert dismissed without reading is exactly the line nobody has to lose.
    ///
    /// No caller may hold `State` while this runs: `runModal` pumps the run loop,
    /// and the drain timer firing inside it would borrow the state a second time.
    fn alert(&self, text: &str) {
        log(text);
        let app = NSApplication::sharedApplication(self.mtm());
        // An accessory app is not front, and an alert behind the user's window is an
        // alert nobody sees. Deprecated in macOS 14 in favour of `activate`, which
        // does not exist before it, so this is the one call every release the binary
        // runs on has.
        #[allow(deprecated)]
        app.activateIgnoringOtherApps(true);
        let alert = NSAlert::new(self.mtm());
        alert.setAlertStyle(NSAlertStyle::Critical);
        alert.setMessageText(&ns_str(APP_TITLE));
        alert.setInformativeText(&ns_str(text));
        alert.addButtonWithTitle(&ns_str("OK"));
        alert.runModal();
    }

    /// Show what a handler brought back, unless it brought back nothing. Every
    /// handler in this file ends this way: the message is worked out while `State`
    /// is borrowed and said after it is not.
    fn report(&self, problem: Option<String>) {
        if let Some(text) = problem {
            self.alert(&text);
        }
    }

    /// The monitor popup, reduced to one line: `reading…` while the enumeration is
    /// in flight, `could not read` when it failed. Selecting it is what shows the
    /// word in the closed popup; `fill_monitors` puts the real items back when an
    /// answer comes.
    fn mark_monitors(&self, text: &str) {
        let Some(popup) = self.ivars().monitors.get() else {
            return;
        };
        popup.removeAllItems();
        popup.addItemWithTitle(&ns_str(text));
        popup.selectItemAtIndex(0);
    }

    /// The target combo's list, reduced to the one in-flight row; this is the
    /// only thing the control ever says about a read, because the field itself
    /// is the user's and keeps its text either way. The field's own text is put
    /// back exactly as it was: the read is about what the panel offers, not
    /// about what the user is configured to switch to, and `removeAllItems`
    /// takes the value with it. A read that hid the number would look like a
    /// lost setting.
    fn mark_targets(&self, text: &str) {
        let Some(combo) = self.ivars().targets.get() else {
            return;
        };
        let keep = combo.stringValue().to_string();
        combo.removeAllItems();
        // The item is deliberately left unselected: selecting it would put the
        // status text in the field, which is the opposite of what this control
        // has to keep saying.
        // SAFETY: `addItemWithObjectValue:` retains the string it is given and only
        // ever reads it as the item's text; the combo owns its items from here on,
        // so the temporary `NSString` can go at the end of the call.
        unsafe { combo.addItemWithObjectValue(&ns_str(text)) };
        combo.setStringValue(&ns_str(&keep));
        // And the value map goes with the items it describes: an index into a list
        // that is not on screen would otherwise answer for a number the user never
        // saw. `fill_targets` puts a real one back with the real items.
        *self.ivars().target_values.borrow_mut() = Vec::new();
    }

    /// Is the "Start at login" box ticked? Read at Save and never copied into
    /// `State`: the control is the state, so a tick taken back before the button is
    /// pressed never reaches launchd.
    fn autostart_checked(&self) -> bool {
        self.ivars()
            .autostart
            .get()
            .is_some_and(|button| button.state() == NSControlStateValueOn)
    }

    /// Bring the window up and take the foreground so the capture field can be
    /// clicked straight away. An accessory app never becomes front on its own, so
    /// without the activation the window appears behind whatever the user was
    /// already looking at.
    fn order_front(&self) {
        let Some(window) = self.ivars().window.get() else {
            return;
        };
        window.makeKeyAndOrderFront(None);
        // Deprecated in macOS 14 in favour of `activate`, which does not exist
        // before it: this is the one call that works on every release the binary
        // runs on.
        #[allow(deprecated)]
        NSApplication::sharedApplication(self.mtm()).activateIgnoringOtherApps(true);
    }

    /// The menu bar item's Settings…, and a second launch's request to show
    /// itself: bring the window up and read the desk again.
    ///
    /// Reading again on show is the difference between a window that reflects the
    /// desk and one that remembers it: the usual reason to open it is that
    /// something was just plugged in or switched. What it does not do is start a
    /// second sweep while the launch one is still waiting on a panel - that read
    /// answers this window too.
    fn show_window(&self) {
        self.order_front();
        let mut state = self.ivars().state.borrow_mut();
        self.read_desk(&mut state);
    }

    /// Push a finished sweep into everything it is for: the popup's items, the
    /// target combo, and the hotkey's cached panel. The caller owns storing the
    /// sweep itself, because it arrives by value and has to be kept.
    ///
    /// One path for both ways a desk arrives - out of the job queue, and out of
    /// `State` when the window is built after the sweep answered - so the two
    /// cannot leave the controls saying different things about the same reads. The
    /// controls themselves may not exist yet: this runs from the drain timer too,
    /// and `fill_monitors` and `fill_targets` answer for a window that is not built
    /// by doing nothing, which is what keeps the sweep's other two uses (the
    /// stored copy, and the hotkey's seed) correct.
    fn apply_desk(&self, state: &mut State, desk: &ddc::Desk) {
        state.displays = desk.entries.clone();
        match &desk.chosen {
            Ok(chosen) => {
                state.targets = chosen.targets.clone();
                // The press that follows writes to the panel this sweep found
                // instead of reading the desk to work out which one that is. The
                // handler still checks the pattern against the config it re-reads,
                // so a panel picked since now costs its own sweep rather than a
                // write to the wrong screen.
                state.hotkeys.seed(chosen.resolved.clone());
            }
            // The desk refused to name a panel - more than one declares inputs, or
            // more than one answers input select - and the sweep is still the
            // answer the window needs: the popup it just filled is where the user
            // picks the panel the refusal is asking for. The target combo keeps the
            // empty-but-editable state it was built in, with no list and no claim
            // about the current input, because nothing was chosen to read.
            Err(e) => log(&format!("could not choose the monitor: {e}")),
        }
        self.fill_monitors(state);
        self.fill_targets(state);
    }

    /// Fill the monitor popup, selecting the panel the config names.
    fn fill_monitors(&self, state: &mut State) {
        // Entries this method added itself, not the enumeration: a refresh that
        // reuses the list (Reset) would otherwise append another copy of each.
        state
            .displays
            .retain(|d| d.label != ddc::AUTO_LABEL && !d.label.ends_with(" (not connected)"));

        // The IOAVService backend names panels properly, but a Mac docked to two
        // identical displays lands in the same place Windows does every day: no
        // pattern tells the panels apart, so a saved name is worth nothing here and
        // `None` is all there is to save. `ddc::find_monitor` then drives the one
        // panel that answers - and refuses the desk when more than one does, because
        // picking a panel the user has not chosen is the one thing this app must
        // never do.
        let nameable = state.displays.iter().any(|d| d.pattern.is_some());
        if !nameable {
            state.cfg.monitor = None;
            state.displays.push(ddc::DisplayEntry {
                label: ddc::AUTO_LABEL.to_string(),
                pattern: None,
            });
        }

        // A `monitor` that matches nothing on the wire (that panel is switched
        // off) in a setup where names do work still has to survive a Save, so it
        // gets an entry of its own rather than being replaced by whatever happens
        // to be connected.
        if nameable
            && let Some(pattern) = state.cfg.monitor.as_deref()
            && !state.displays.iter().any(|d| matches_pattern(pattern, d))
        {
            state.displays.push(ddc::DisplayEntry {
                label: format!("{pattern} (not connected)"),
                pattern: Some(pattern.to_string()),
            });
        }

        let Some(popup) = self.ivars().monitors.get() else {
            return;
        };
        popup.removeAllItems();
        for entry in &state.displays {
            popup.addItemWithTitle(&ns_str(&entry.label));
        }
        // Selecting programmatically sends no action, so pre-selecting cannot be
        // mistaken for a choice: `monitor` stays as the file has it until the user
        // picks something.
        let selected = state
            .cfg
            .monitor
            .as_deref()
            .and_then(|pattern| {
                state
                    .displays
                    .iter()
                    .position(|d| matches_pattern(pattern, d))
            })
            // Nothing the file names is on the wire. When no panel here has a
            // unique name either, the auto entry is what Save writes, so that is
            // what the popup shows.
            .or_else(|| state.displays.iter().position(|d| d.pattern.is_none()))
            // With one panel, show it: "whichever single monitor is there" means
            // this one today.
            .or_else(|| (state.displays.len() == 1).then_some(0));
        if let Some(index) = selected {
            popup.selectItemAtIndex(index as isize);
        }
    }

    /// The current input as text, and the input list the monitor declared.
    fn fill_targets(&self, state: &mut State) {
        if let Some(label) = self.ivars().current.get() {
            let current = match state.targets.current {
                Some(value) => vesa::describe(value),
                // A panel that will not say which input it is on is a normal
                // panel, not a failed read. It is also not the config's own
                // target: that would claim the monitor is already on what the
                // user has only asked it to become.
                None => "\u{2014}".to_string(),
            };
            label.setStringValue(&ns_str(&current));
        }

        let target = state.cfg.target_input;
        // Only what this panel declared, and nothing else. A string with no
        // `60(...)` leaves the list empty rather than filled with every MCCS input
        // value: such a list is a claim about a monitor this app failed to ask.
        // A capability read that never answered arrives the same way - empty -
        // with the current input still whatever the 0x60 read gave, because an
        // unreadable list is worth less than the value the panel did answer
        // with. The saved value is never appended as an extra item either - a
        // number left over from an old experiment must not reappear as if the
        // monitor offered it. The field is editable and Save takes any number
        // in it, so the value off the panel's own OSD is still one keystroke
        // away, and the placeholder spells out the form.
        let values: Vec<u16> = state.targets.values.iter().map(|v| *v as u16).collect();

        let Some(combo) = self.ivars().targets.get() else {
            return;
        };
        // The items and the field's text go together: this clears the selection, and
        // the match below then sets the text anew - the chosen item when the panel
        // declares the saved value, the saved decimal when it does not - so a number
        // from the last read can never sit in the field unchosen.
        combo.removeAllItems();
        // The list and the value map are replaced together, and the map is stored
        // before the items are added: Save reads the selected index against it, so
        // the two must never be a rebuild apart, and a stale entry could never
        // answer for an item that is gone.
        *self.ivars().target_values.borrow_mut() = values.clone();
        for value in &values {
            // SAFETY: `addItemWithObjectValue:` retains the string it is given and
            // only ever reads it as the item's text; the combo owns its items from
            // here on, so the temporary `NSString` can go at the end of this loop.
            unsafe { combo.addItemWithObjectValue(&ns_str(&vesa::describe(*value))) };
        }
        // No action is sent by any of this either: `target_input` changes when Save
        // reads the field, not when the list is rebuilt.
        match values.iter().position(|value| *value == target) {
            // An item is selected only when the panel declares that value, and
            // selecting also puts the item's text in the editable part, which is
            // what the user sees as the current setting.
            Some(index) => combo.selectItemAtIndex(index as isize),
            // No item to select (no list, or a saved value the panel does not
            // declare): the decimal goes in as the field's own text, which keeps
            // the field editable and is exactly what Save parses back out of it.
            // Otherwise a config that says 26 would hide behind a placeholder and
            // Save would act on a number the user never saw. `0` stays blank: it
            // means unset and Save refuses it.
            None => {
                let text = if target != 0 {
                    vesa::describe(target)
                } else {
                    String::new()
                };
                combo.setStringValue(&ns_str(&text));
            }
        }
    }

    /// The hotkey field: the captured combo if there is one, the config's
    /// otherwise, in the short `⌃⌥⇧M` form the eye can check.
    fn fill_hotkey(&self, state: &mut State) {
        let shown = match &state.capture {
            Some(combo) => combo.display(),
            None => combo_text(&state.cfg.hotkey),
        };
        if let Some(field) = self.ivars().capture.get() {
            field.setStringValue(&ns_str(&shown));
        }
    }

    /// The whole desk, off the main thread, in one sweep: the popup's items, the
    /// chosen panel's current input and input list, and the panel position the
    /// hotkey keeps.
    ///
    /// This is the single job that replaced two. The listing and the input read
    /// each enumerated the desk and read every panel's capability string for
    /// themselves, so the window waited through both sweeps, one behind the other
    /// on the hardware lock; the hotkey then read the desk a third time when its
    /// first press found its cache empty. One sweep, and its `Resolved` handed to
    /// [`hotkey::HotkeyController::seed`], is what makes the window and the first
    /// press cost nothing on top of the read that has to happen anyway.
    ///
    /// Both controls carry the wait, because both are answered by this one job. A
    /// sweep already running is not started again: it is the same question, already
    /// asked, and its answer fills these controls whenever it lands.
    fn read_desk(&self, state: &mut State) {
        if state.desk_reading {
            return;
        }
        state.desk_reading = true;
        self.mark_monitors(READING);
        self.mark_targets(READING_INPUTS);
        let pattern = state.cfg.monitor.clone();
        self.spawn_job(state, move || {
            JobResult::Desk(ddc::read_desk(pattern.as_deref()).map_err(|e| format!("{e:#}")))
        });
    }

    /// The selected monitor's current input and declared input list, likewise.
    ///
    /// The two refreshes that need nothing but a list - another monitor picked in
    /// the popup, and the Reset that names a different panel - call this rather
    /// than `read_desk`: the popup already holds every name the sweep found.
    fn read_targets(&self, state: &mut State) {
        self.mark_targets(READING_INPUTS);
        // The stored sweep describes the panel the popup named before this choice,
        // so it is no longer the answer to "what is the desk like": a later fill
        // reads the desk again rather than showing this panel's list beside the
        // other panel's readings.
        state.desk = None;
        let pattern = state.cfg.monitor.clone();
        self.spawn_job(state, move || {
            JobResult::Targets(ddc::read_targets(pattern.as_deref()).map_err(|e| format!("{e:#}")))
        });
    }

    /// "Switch now": the menu's job is to start it, the worker's to write the
    /// monitor. `delay_ms` is deliberately not waited here - that grace period
    /// exists for the hotkey, whose keys are still down when it fires.
    ///
    /// Returns what the user has to be told in an alert; the write itself is silent
    /// while it runs, because the window may not even be open to hear it in.
    fn switch_now(&self) -> Option<String> {
        let state = self.ivars().state.borrow_mut();
        let cfg = state.saved_cfg.clone();
        // The same refusal Save and the CLI apply: 0 is the template's "unset", and
        // on some panels writing 0 to Input Select means no source at all.
        if cfg.target_input == 0 {
            return Some("target_input is 0: pick the input the other machine uses".to_string());
        }
        // The worker writes the monitor and brings back the panel it landed on; the
        // panel goes to the log, which is what gets sent in when a hotkey moves the
        // wrong screen.
        self.spawn_job(&state, move || {
            JobResult::Applied(ddc::apply(&cfg).map_err(|e| format!("{e:#}")))
        });
        None
    }

    /// Write the controls to the config file, then put the captured combo on the
    /// wire - or put both back. The file and the live registration must never
    /// disagree: the worker that handles a press re-reads the file, so a config
    /// saved with a hotkey that was refused would switch to a target the user never
    /// agreed to.
    ///
    /// Returns the sentence the user has to be told, in an alert, by the caller:
    /// `State` cannot be borrowed while `runModal` pumps the run loop. A save that
    /// worked says nothing in the window - the hotkey field has changed and the log
    /// has the rest.
    fn save(&self) -> Option<String> {
        // Take the keyboard away first, for two reasons. `stringValue` is what the
        // control holds, not what is sitting in an open field editor, so a
        // Return-to-Save with the target field half-edited would save the old
        // number; and resigning ends a capture, which is what clicking Save does
        // on Windows too.
        // It happens before `State` is borrowed because resigning re-enters this
        // object (`CaptureField::resign_first_responder`), and a borrow held across
        // it would be a re-entrant one.
        if let Some(window) = self.ivars().window.get() {
            window.makeFirstResponder(None);
        }
        let mut state = self.ivars().state.borrow_mut();
        let hotkey = match &state.capture {
            Some(combo) => combo.spec(),
            None => state.cfg.hotkey.clone(),
        };
        // What is in the field wins over what is selected: the control is editable
        // precisely so a panel that does not declare its inputs can still be
        // configured, and a value the capability string omits is not a value the
        // panel does not answer to. A picked item leaves its own text in the
        // field, and that text is the decimal number and nothing else, so the
        // leading token is the value whether it was chosen or typed - the same
        // rule the Windows combo uses.
        let typed = self
            .ivars()
            .targets
            .get()
            .map_or_else(String::new, |combo| combo.stringValue().to_string());
        let target = match parse_num(typed.split_whitespace().next().unwrap_or("")) {
            Ok(value) => value,
            // Not a number: so the field is empty or holds something the user
            // typed that is not a value. An item's position in the list is the
            // other way to a value - and the list is empty while a read is in
            // flight, which is the same answer as "nothing picked yet".
            Err(_) => {
                let index = self
                    .ivars()
                    .targets
                    .get()
                    .map_or(-1, |combo| combo.indexOfSelectedItem());
                match self.ivars().target_values.borrow().get(index as usize) {
                    Some(value) => *value,
                    None => {
                        return Some(format!("target input: {}", vesa::TYPED_HINT));
                    }
                }
            }
        };
        // 0 is the template's "not set yet"; the CLI refuses to switch with it, and
        // on some panels writing 0 to Input Select means no source at all.
        if target == 0 {
            return Some("0 means unset: pick the input to switch to".to_string());
        }

        let next = Config {
            hotkey,
            target_input: target,
            monitor: state.cfg.monitor.clone(),
            // The window has no controls for these since the Advanced section
            // went, so Save writes back exactly what the file had: a hand-set
            // `delay_ms` or `[[pre_writes]]` survives every save.
            delay_ms: state.cfg.delay_ms,
            pre_writes: state.cfg.pre_writes.clone(),
        };
        let path = config::config_path();
        if let Err(e) = config::save(&next) {
            return Some(format!("could not write {}: {e}", path.display()));
        }

        match state.hotkeys.apply(&next.hotkey) {
            Ok(()) => {
                let shown = combo_text(&next.hotkey);
                state.saved_cfg = next.clone();
                state.cfg = next;
                state.capture = None;
                self.fill_hotkey(&mut state);
                // The login item follows the config onto disk - Save is the only
                // thing in this window that writes to the OS - and a failure there
                // is said and not fatal: the file is written and the hotkey is
                // live, so the save did happen.
                log(&format!("saved: {shown} -> {}", vesa::describe(target)));
                match set_autostart(self.autostart_checked()) {
                    Ok(()) => None,
                    Err(e) => {
                        log(&format!("autostart failed: {e:#}"));
                        Some(format!("saved, but autostart did not: {e:#}"))
                    }
                }
            }
            Err(e) => {
                // `apply` has already put the previous combo back on the wire; the
                // file follows it, so what is on disk describes what is live.
                state.cfg = state.saved_cfg.clone();
                state.capture = None;
                self.fill_hotkey(&mut state);
                if let Err(rollback) = config::save(&state.saved_cfg) {
                    // Now they genuinely do disagree, and the user has to be told
                    // which one to fix by hand.
                    Some(format!(
                        "{e}; and {} could not be put back: {rollback}",
                        path.display()
                    ))
                } else {
                    Some(format!("not saved: {e}"))
                }
            }
        }
    }

    /// The Reset confirmation: the same question the Windows dialog asks, in an
    /// alert because a menu bar app has no sheet to attach one to. `false` for
    /// Cancel and for any other way out, which is the same answer.
    fn ask_reset(&self) -> bool {
        let alert = NSAlert::new(self.mtm());
        alert.setAlertStyle(NSAlertStyle::Warning);
        alert.setMessageText(&ns_str(&format!(
            "Reset {APP_TITLE} to its default settings?"
        )));
        alert.setInformativeText(&ns_str("Your current config is replaced."));
        alert.addButtonWithTitle(&ns_str("Reset"));
        alert.addButtonWithTitle(&ns_str("Cancel"));
        // Buttons are reported by the order they were added in, not the order they
        // appear in, so the first one added is the one to test for.
        alert.runModal() == NSAlertFirstButtonReturn
    }

    /// The close-button confirmation. `Quit` is the first button because that is
    /// what the red button means here, and `false` for Cancel and any other way out.
    fn ask_quit(&self) -> bool {
        let alert = NSAlert::new(self.mtm());
        alert.setMessageText(&ns_str(&format!("Quit {APP_TITLE}?")));
        alert.addButtonWithTitle(&ns_str("Quit"));
        alert.addButtonWithTitle(&ns_str("Cancel"));
        alert.runModal() == NSAlertFirstButtonReturn
    }

    /// Rewrite the shipped template and read it back: the way out of a
    /// hand-corrupted file without leaving the app. As in `save`, the answer is the
    /// failure to put up an alert for, and silence means it worked.
    fn reset(&self) -> Option<String> {
        let mut state = self.ivars().state.borrow_mut();
        let path = config::config_path();
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Err(e) = std::fs::write(&path, config::template()) {
            return Some(format!("could not write {}: {e}", path.display()));
        }
        let fresh = match config::load_status() {
            LoadStatus::Ok(cfg) => cfg,
            // The template went through a moment ago, so this is a filesystem or a
            // permissions problem, and the path is the useful part of the message.
            LoadStatus::Missing(at) => {
                return Some(format!("{} vanished as it was written", at.display()));
            }
            LoadStatus::Invalid(at, msg) => {
                return Some(format!("{}: {msg}", at.display()));
            }
        };
        state.cfg = fresh.clone();
        state.saved_cfg = fresh.clone();
        state.capture = None;
        self.fill_hotkey(&mut state);
        self.fill_monitors(&mut state);
        self.fill_targets(&mut state);
        // The template's combo is now the one the file names. If another app owns
        // those keys the template stays on disk - that is what a reset is for - but
        // the user is told the key is not live yet.
        if let Err(e) = state.hotkeys.apply(&fresh.hotkey) {
            return Some(format!("reset, but the hotkey is not live: {e}"));
        }
        let shown = combo_text(&fresh.hotkey);
        log(&format!(
            "reset the config to the template; {shown} is live"
        ));
        // The template names a monitor, so the input list has to be read again.
        self.read_targets(&mut state);
        None
    }

    // ---- capture, driven by `CaptureField` -------------------------------

    /// The field has the keyboard: the live combo is unregistered so that its own
    /// keys can reach the field at all. The accent colour the field puts on itself
    /// is the whole announcement - with no status line there is nothing else to say
    /// it in, and the caption under the field has said what a click means since
    /// before this did.
    fn capture_began(&self) {
        self.ivars().state.borrow_mut().hotkeys.suspend();
    }

    /// The field has let go of the keyboard, by any route.
    fn capture_ended(&self) {
        let problem = {
            let mut state = self.ivars().state.borrow_mut();
            state.hotkeys.resume().err().map(|e| e.to_string())
        };
        self.report(problem);
    }

    /// Esc: forget the captured combo and show the one that is saved.
    fn capture_cancelled(&self) {
        let mut state = self.ivars().state.borrow_mut();
        state.capture = None;
        self.fill_hotkey(&mut state);
    }

    /// A usable combo: the config's own syntax goes into `capture`, the short form
    /// into the field, because what is shown is not what gets saved. The field
    /// showing the new combo is the confirmation; Save is what makes it live.
    fn capture_recorded(&self, combo: KeyCombo) {
        let mut state = self.ivars().state.borrow_mut();
        state.capture = Some(combo);
        self.fill_hotkey(&mut state);
    }

    /// A named key with nothing held with it is a key every window on the desktop
    /// would have to give up, so it is refused - and a field that refuses without a
    /// word looks dead, which is the one thing a capture field may not look like.
    fn capture_needs_modifier(&self) {
        self.alert("add Control, Option, Shift or Command to it");
    }

    /// The numpad, the media keys and the IME keys never become a combo. Same
    /// reason as above for saying it out loud.
    fn capture_unknown_key(&self) {
        self.alert("that key has no name in a combo: use a letter, a digit, F1-F24 or an arrow");
    }

    /// Run `work` on its own thread and leave the result in the queue the drain
    /// timer reads.
    ///
    /// A thread per request rather than a queue worker: a sweep and a target read
    /// legitimately overlap when another monitor is picked mid-refresh, and a panel
    /// that has stopped answering must not be able to stall the other one. The
    /// result is queued before the thread exits, so the timer can never see a job
    /// whose payload is not there yet.
    fn spawn_job(&self, state: &State, work: impl FnOnce() -> JobResult + Send + 'static) {
        let jobs = Arc::clone(&state.jobs);
        std::thread::spawn(move || {
            let result = work();
            jobs.lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(result);
        });
    }
}

// ---- control builders ----------------------------------------------------

/// The input to switch to: AppKit's editable combo, so the list the monitor
/// declared is a starting point rather than the whole range a panel answers to -
/// the same deal the Windows `CBS_DROPDOWN` gives. The value map behind the items
/// is in `Ivars::target_values`, because an `NSComboBox` item is a string with no
/// tag to hang a number on.
fn combo_box(mtm: MainThreadMarker) -> Retained<NSComboBox> {
    let combo = NSComboBox::new(mtm);
    combo.setEditable(true);
    combo.setSelectable(true);
    // Completion is what turns a field you are typing a number into into a field
    // that fights you: the items are plain decimals, so half of them start with
    // the digit just typed ("1" completes to 10, 11, 12 ...). The list is there to
    // be opened, not to guess.
    combo.setCompletes(false);
    // Long input lists (a KVM reports a dozen) get a scroll view instead of a
    // window-taller menu; 10 is what fits the space the row has.
    combo.setNumberOfVisibleItems(10);
    combo.setPlaceholderString(Some(&ns_str(vesa::TYPED_HINT)));
    combo.setToolTip(Some(&ns_str(
        "Pick from the list, or type the number the monitor's OSD shows. Decimal or 0x.",
    )));
    fixed_width(&combo, CONTROL_WIDTH);
    combo.setTranslatesAutoresizingMaskIntoConstraints(false);
    combo
}

/// A popup that picks one of a list, at the width every wide control shares.
fn popup(mtm: MainThreadMarker) -> Retained<NSPopUpButton> {
    let popup = NSPopUpButton::new(mtm);
    popup.setMenu(Some(&NSMenu::new(mtm)));
    fixed_width(&popup, CONTROL_WIDTH);
    popup.setTranslatesAutoresizingMaskIntoConstraints(false);
    popup
}

/// The label half of a row, in a fixed column so the controls after it line up.
fn caption(text: &str, mtm: MainThreadMarker) -> Retained<NSTextField> {
    let label = NSTextField::labelWithString(&ns_str(text), mtm);
    fixed_width(&label, CAPTION_WIDTH);
    label.setTranslatesAutoresizingMaskIntoConstraints(false);
    label
}

/// A label that shows a value the code owns: the current input.
fn value_label(mtm: MainThreadMarker) -> Retained<NSTextField> {
    let label = NSTextField::labelWithString(&ns_str("-"), mtm);
    label.setTranslatesAutoresizingMaskIntoConstraints(false);
    label
}

/// A label in the secondary colour and the small font: the two hints.
fn secondary_label(mtm: MainThreadMarker, text: &str) -> Retained<NSTextField> {
    let label = NSTextField::labelWithString(&ns_str(text), mtm);
    label.setTextColor(Some(&NSColor::secondaryLabelColor()));
    label.setFont(Some(&NSFont::systemFontOfSize(SMALL_FONT)));
    label.setTranslatesAutoresizingMaskIntoConstraints(false);
    label
}

/// A row of "caption - control", which is how the Windows template lays every
/// labelled field out.
fn labelled_row(mtm: MainThreadMarker, text: &str, control: &NSView) -> Retained<NSStackView> {
    let row = NSStackView::new(mtm);
    row.setOrientation(NSUserInterfaceLayoutOrientation::Horizontal);
    row.setSpacing(CAPTION_GAP);
    row.setAlignment(NSLayoutAttribute::LastBaseline);
    row.setTranslatesAutoresizingMaskIntoConstraints(false);
    row.addArrangedSubview(&caption(text, mtm));
    row.addArrangedSubview(control);
    row
}

/// A push button wired to `action` on the app delegate.
fn push_button(
    mtm: MainThreadMarker,
    title: &str,
    action: Sel,
    target: &App,
) -> Retained<NSButton> {
    let button = NSButton::new(mtm);
    button.setTitle(&ns_str(title));
    button.setBezelStyle(NSBezelStyle::Push);
    button.setTranslatesAutoresizingMaskIntoConstraints(false);
    // SAFETY: `action` is a selector `App` implements with a single sender
    // argument, and the target outlives the button: `run` holds the delegate for
    // the life of the run loop, and AppKit does not retain a control's target.
    unsafe {
        button.setTarget(Some(target));
        button.setAction(Some(action));
    }
    button
}

/// A menu item wired to `action` on the app delegate. `key` is the character half
/// of the shortcut, and Command is the modifier a key equivalent carries by
/// default.
fn menu_item(
    mtm: MainThreadMarker,
    title: &str,
    key: &str,
    action: Sel,
    target: &App,
) -> Retained<NSMenuItem> {
    let item = NSMenuItem::new(mtm);
    item.setTitle(&ns_str(title));
    if !key.is_empty() {
        item.setKeyEquivalent(&ns_str(key));
    }
    // SAFETY: as for the buttons - `App` implements `action`, and `run` holds the
    // delegate for as long as the menu exists.
    unsafe {
        item.setTarget(Some(target));
        item.setAction(Some(action));
    }
    item
}

/// Pin a view's width, so the layout has one number to lay out against instead of
/// whatever the longest monitor name happens to be.
fn fixed_width(view: &NSView, width: f64) {
    view.addConstraint(&view.widthAnchor().constraintEqualToConstant(width));
}

/// The menu bar glyph: a monitor. Drawn rather than shipped as a resource, so
/// there is one fewer file to keep in step with the app, and `setTemplate` is what
/// makes the menu bar invert it for dark mode.
fn monitor_icon() -> Retained<NSImage> {
    let image = NSImage::new();
    // `NSImage::new` starts empty; the size has to be there before `lockFocus`,
    // because that is what decides the resolution of the representation it makes.
    image.setSize(NSSize::new(ICON_SIZE, ICON_SIZE));
    // What is drawn is a shape in the current colour: for a template image the
    // menu bar keeps only the coverage, so black here means "the bar's own text
    // colour", whatever that turns out to be. `lockFocus` is deprecated in favour
    // of a drawing handler, which would need a block-FFI dependency for one glyph.
    #[allow(deprecated)]
    image.lockFocus();
    NSColor::blackColor().set();
    let screen = NSRect::new(NSPoint::new(1.5, 5.5), NSSize::new(ICON_SIZE - 3.0, 10.0));
    let path = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(screen, 2.0, 2.0);
    // The stand: a neck from the bottom of the screen and a foot under it.
    let middle = ICON_SIZE / 2.0;
    path.moveToPoint(NSPoint::new(middle, 5.5));
    path.lineToPoint(NSPoint::new(middle, 2.5));
    path.moveToPoint(NSPoint::new(middle - 3.5, 2.0));
    path.lineToPoint(NSPoint::new(middle + 3.5, 2.0));
    path.setLineWidth(1.25);
    path.stroke();
    #[allow(deprecated)]
    image.unlockFocus();
    image.setTemplate(true);
    image
}

/// `&str` as an owning `NSString`. Every control here is built from Rust text of
/// some length, so the borrowed-literal form is not the one that fits.
fn ns_str(text: &str) -> Retained<NSString> {
    NSString::from_str(text)
}

/// A hotkey spec as the user reads it, falling back to the raw text when the file
/// holds something this parser refuses: the field has to show what is really saved,
/// not a cleaned-up lie.
fn combo_text(spec: &str) -> String {
    KeyCombo::parse(spec)
        .map(|combo| combo.display())
        .unwrap_or_else(|_| spec.to_string())
}

/// Does a config `monitor` pattern select this enumerated display? The same test
/// `ddc::find_monitor` uses: the pattern it generated itself, or a
/// case-insensitive substring of what the panel calls itself. An entry with no
/// pattern (two panels the backend cannot name apart, or the auto entry) is
/// matched only by a saved config that says the same thing about it.
fn matches_pattern(pattern: &str, entry: &ddc::DisplayEntry) -> bool {
    entry.pattern.as_deref() == Some(pattern)
        || entry.label.to_lowercase().contains(&pattern.to_lowercase())
}

// ---- start with the OS ---------------------------------------------------

/// Where the LaunchAgent lives when the box is ticked:
/// `~/Library/LaunchAgents/io.dotslash.monswitch.plist`, in the directory the
/// README's "Start at login" section names. One path for the checkbox and for a
/// hand-written file, so the two cannot disagree about what is installed.
///
/// `home_dir` rather than `config_dir`: launchd reads the real home directory, and
/// `config_dir` on macOS is `~/Library/Application Support`, which launchd never
/// looks at.
fn agent_path() -> Option<PathBuf> {
    let home = dirs::home_dir()?;
    Some(
        home.join("Library")
            .join("LaunchAgents")
            .join(format!("{AGENT_LABEL}.plist")),
    )
}

/// Is an agent installed? The file is the state the box shows: whether launchd has
/// it loaded right now is not something a tick can change, and a file written since
/// the last login is loaded by the next one, which is what the label promises.
fn agent_installed() -> bool {
    agent_path().is_some_and(|path| path.exists())
}

/// This job's launchd target: `gui/<uid>/io.dotslash.monswitch`.
///
/// `enable` and `disable` are aimed at a target rather than at the plist, so the
/// uid of the domain has to be in the string. It comes from `id -u`, the same way
/// the launchd documentation writes it, because the uid is the login session's and
/// not this process's effective one to read without a `libc` dependency.
fn agent_target() -> Result<String> {
    let output = Command::new("id")
        .arg("-u")
        .output()
        .map_err(|e| anyhow!("could not run id -u: {e}"))?;
    let uid = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if !output.status.success() || uid.is_empty() {
        return Err(anyhow!(
            "`id -u` gave no uid: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(format!("gui/{uid}/{AGENT_LABEL}"))
}

/// Make the OS match the tick: write the agent and enable it, or disable it and
/// take the file back out. Save calls it and nothing else does.
///
/// The entry names the binary that is running, so there is no installer, no
/// self-copy and no relaunch - which makes where the file lives part of the
/// setting, and is the thing the README has to tell the user to get right: keep the
/// binary somewhere permanent, because moving it means ticking the box off and on
/// again afterwards.
///
/// Deliberately `enable`/`disable` and never `load`/`unload`: the `disable` state is
/// a stored flag that survives without stopping anything, so unchecking the box
/// turns the *next login* off and leaves the process the user is clicking in
/// alone. `unload -w` does the opposite - it tears the job down, and when this very
/// process was started by that job it kills the app in the middle of the Save that
/// asked for it. `launchctl` also rejects `load` on a job it already holds and
/// `unload` on one it does not, which is a failure to report about a box that is
/// already in the state the user wanted.
fn set_autostart(enable: bool) -> Result<()> {
    let Some(path) = agent_path() else {
        return Err(anyhow!("could not find your home directory"));
    };

    if enable {
        let program =
            std::env::current_exe().map_err(|e| anyhow!("could not find this executable: {e}"))?;
        // The file first, then the flag: a plist on disk is the state the box shows
        // and the thing launchd reads at the next login, so a failure after the
        // write still leaves the user's tick installed rather than silently undone.
        // The file is rewritten every time - a copy the user edited by hand goes
        // back to what the box means - and clearing a `disable` left over from an
        // earlier uncheck is exactly what `enable` is for.
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)
                .map_err(|e| anyhow!("could not create {}: {e}", dir.display()))?;
        }
        std::fs::write(&path, agent_plist(&program))
            .map_err(|e| anyhow!("could not write {}: {e}", path.display()))?;
        return launchctl("enable", &agent_target()?);
    }

    // `disable` before the file goes: it is what stops a copy launchd has already
    // read from being brought back by `KeepAlive` for the rest of this session. Its
    // failure is reported but does not hold the removal up, because with no plist
    // there is nothing for launchd to run at the next login either way, and a box
    // that would not come off would be the worse bug. A uid that cannot be read is
    // one of those failures rather than a reason to leave the file in place.
    let disabled = match agent_target() {
        Ok(target) => launchctl("disable", &target),
        Err(e) => Err(e),
    };
    let removed = match std::fs::remove_file(&path) {
        Ok(()) => Ok(()),
        // Somebody else undid it while the window was open: that is the state the
        // box asks for, not a failure.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(anyhow!("could not remove {}: {e}", path.display())),
    };
    disabled.and(removed)
}

/// `launchctl enable|disable <target>`, with launchd's own words when it has any.
///
/// A process spawn on the main thread, so it blocks the window for as long as
/// launchd takes: tens of milliseconds, on a click the user made deliberately, and
/// it pumps no run loop, which is what keeps `State`'s borrow across the call
/// un-re-enterable.
fn launchctl(operation: &str, target: &str) -> Result<()> {
    let output = Command::new("launchctl")
        .arg(operation)
        .arg(target)
        .output()
        .map_err(|e| anyhow!("could not run launchctl {operation}: {e}"))?;
    if output.status.success() {
        return Ok(());
    }
    // launchd's own sentence when it has one, the exit status when it does not.
    let reason = String::from_utf8_lossy(&output.stderr).trim().to_string();
    Err(anyhow!(
        "launchctl {operation} {target} failed: {}",
        if reason.is_empty() {
            output.status.to_string()
        } else {
            reason
        }
    ))
}

/// The LaunchAgent's XML, pointed at the binary that is running now, with `--tray`
/// after it: a job launchd starts at every login must come up in the menu bar, not
/// as a window on top of whatever the user was doing. The same binary with no
/// argument opens the window, which is what double-clicking it means, so the flag is
/// the only difference between the two ways in.
///
/// Built as a string rather than through `SMAppService`, because that API needs
/// macOS 13 and this binary supports macOS 12; and rather than through a plist
/// crate, because the file is a dozen lines of a format in which the only character
/// an executable path can trip over is the ampersand. The directory, `RunAtLoad` and
/// `KeepAlive` are what the README's "Start at login" section documents; the label
/// is this app's own. `RunAtLoad` starts it at login and `KeepAlive` brings it back
/// if the process dies, which is the difference between a hotkey and a suggestion.
fn agent_plist(program: &Path) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>Label</key>
	<string>{AGENT_LABEL}</string>
	<key>ProgramArguments</key>
	<array>
		<string>{program}</string>
		<string>--tray</string>
	</array>
	<key>RunAtLoad</key>
	<true/>
	<key>KeepAlive</key>
	<true/>
</dict>
</plist>
"#,
        program = xml_escape(&program.display().to_string()),
    )
}

/// The characters XML will not take literally in element text. An ampersand is legal
/// in a macOS path, and a plist launchd cannot parse is worse than no plist.
fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

// ---- process entry -------------------------------------------------------

/// The window, the menu bar item and the run loop. Returns when the user quits -
/// the window's close button after asking, or the menu without asking - or straight
/// away if another MonSwitch is already running.
///
/// `start_hidden` is what the LaunchAgent passes (`--tray`): a job that runs at
/// every login has no business covering the screen. A binary launched from Finder or
/// the shell opens the window, because that is what opening an app means.
pub fn run(start_hidden: bool) -> Result<()> {
    // AppKit is main-thread only, and the thread `main` starts on is that thread.
    // Any other answer is a bug in how this was called.
    let mtm = MainThreadMarker::new()
        .ok_or_else(|| anyhow!("the settings window must run on the main thread"))?;
    let app = NSApplication::sharedApplication(mtm);
    // No Dock tile and no application menu: this is a hotkey with a settings
    // window, and the menu bar item is how it is reached. A Regular app would take
    // a Dock slot the user never asked for and put a second, emptier menu in the
    // bar. Set before anything can appear, including the error alert below, so no
    // path through this function shows a Dock icon.
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);

    // Before anything visible: a second copy would register the same hotkey, fail,
    // and leave a phantom process beside the one that works.
    if !single_instance() {
        log("another MonSwitch is running; asked it to show its window");
        ask_running_instance_to_show();
        return Ok(());
    }

    // No manager means no hotkey ever, which is no app at all: this is the one
    // startup failure that cannot be reported in the window, because there would be
    // nothing left to show it in.
    let mut hotkeys = match hotkey::HotkeyController::new() {
        Ok(controller) => controller,
        Err(e) => {
            return startup_error(mtm, &format!("could not take over the hotkey keys: {e:#}"));
        }
    };
    // Why the hotkey does not work yet, in the words an alert says out loud. Empty
    // means the app came up healthy.
    let (cfg, mut problem) = match config::load_status() {
        LoadStatus::Ok(cfg) => (cfg, String::new()),
        // Neither of these has a usable combo, so the hotkey is left unregistered
        // rather than failing startup: the window is the fix.
        LoadStatus::Missing(path) => (
            Config::default(),
            format!(
                "no config at {} yet - pick an input and press Save",
                path.display()
            ),
        ),
        // The serde message already names the key that broke.
        LoadStatus::Invalid(path, msg) => (Config::default(), format!("{}: {msg}", path.display())),
    };
    // The template ships `target_input = 0x00`, which the CLI refuses to switch
    // with. Grabbing a global hotkey for a config that cannot do anything is worse
    // than showing the window and saying why.
    if problem.is_empty() && cfg.target_input == 0 {
        problem = "target_input is 0: pick the input the other machine uses".to_string();
    }
    // Registering is for a config that parsed and has a target; anything else has
    // nothing for the key to do.
    if problem.is_empty()
        && let Err(e) = hotkeys.apply(&cfg.hotkey)
    {
        problem = e.to_string();
    }
    let saved_cfg = cfg.clone();
    // Unconditional, and after the registration so the line says what the app
    // actually came up as: an empty problem is a healthy start, anything else is the
    // reason the key does nothing, and `apply` has already logged the combo it took
    // or the one it refused. A start whose failure never reached the window has this
    // line as its only record.
    log(&format!("starting: {problem}"));

    let state = State {
        hotkeys,
        cfg,
        saved_cfg,
        displays: Vec::new(),
        targets: ddc::Targets::default(),
        // Nothing has been swept and nothing is sweeping: `build`, which the run
        // loop calls first, is what starts the one sweep of this process.
        desk: None,
        desk_reading: false,
        capture: None,
        jobs: Arc::new(Mutex::new(Vec::new())),
    };
    // A plain launch shows the window; a login start does not, unless there is a
    // reason the user has to act on.
    let delegate = App::new(mtm, state, !start_hidden || !problem.is_empty(), problem);
    // `setDelegate` is a weak reference, so this local is what keeps the window,
    // the menu bar item and the hotkey alive: `run` does not return until the loop
    // ends, and the ivars go with it.
    app.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
    app.run();
    // Only the menu's Quit and the close button's confirmation get here, both
    // through `terminate:`.
    Ok(())
}

/// True when this process holds the one-instance lock, which it keeps until it
/// exits: the descriptor is deliberately leaked, because closing it while running
/// would let a second copy start beside it.
fn single_instance() -> bool {
    let dir = config::config_dir();
    if let Err(e) = std::fs::create_dir_all(&dir) {
        // A config directory that cannot be made is a real problem, but it is one
        // Save reports when it fails to write there, not a reason to refuse to run.
        log(&format!("could not create {}: {e}", dir.display()));
        return true;
    }
    let path = dir.join("lock");
    let file = match std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        Ok(file) => file,
        Err(e) => {
            log(&format!("could not open {}: {e}", path.display()));
            return true;
        }
    };
    // SAFETY: `fd` is a live descriptor and the operation is a non-blocking
    // exclusive lock, which cannot leave this process waiting.
    if unsafe { flock(file.as_raw_fd(), LOCK_EX | LOCK_NB) } == 0 {
        std::mem::forget(file);
        return true;
    }
    let error = std::io::Error::last_os_error();
    if error.raw_os_error() == Some(EWOULDBLOCK) {
        return false;
    }
    // A lock refused for some other reason (a read-only volume, permissions) is a
    // lock that could not be read: running anyway beats refusing to start over it,
    // which is the same call the Windows named mutex makes.
    log(&format!("could not lock {}: {error}", path.display()));
    true
}

/// Tell the running instance to show its window. Distributed rather than a socket
/// or a Mach port because it needs no listening side, is already scoped to this
/// user's login session, and arrives on the observer's main thread.
fn ask_running_instance_to_show() {
    let center = NSDistributedNotificationCenter::defaultCenter();
    // Delivered synchronously on purpose: this process exits the moment the post
    // returns, and an ordinary distributed post is queued and would go with it.
    // SAFETY: the name is ours, and there is no object or user info to type.
    unsafe {
        center.postNotificationName_object_userInfo_deliverImmediately(
            &ns_str(SHOW_NOTIFICATION),
            None,
            None,
            true,
        )
    };
}

/// A start that cannot go on, said where a `.app` launched from Finder can be
/// heard: it has no console and its stderr reaches nobody, so the user would be
/// left staring at the absence of a menu bar icon.
fn startup_error(mtm: MainThreadMarker, text: &str) -> Result<()> {
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    // An accessory app is not front, and an alert behind the user's window is an
    // alert nobody sees.
    #[allow(deprecated)]
    app.activateIgnoringOtherApps(true);
    let alert = NSAlert::new(mtm);
    alert.setAlertStyle(NSAlertStyle::Critical);
    alert.setMessageText(&ns_str(APP_TITLE));
    alert.setInformativeText(&ns_str(text));
    alert.addButtonWithTitle(&ns_str("OK"));
    alert.runModal();
    log(&format!("startup failed: {text}"));
    Err(anyhow!(text.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The LaunchAgent is hand-built XML, so the three things that can go wrong
    /// with it are checked here: that it says the job the README documents, that it
    /// starts the binary hidden (`--tray`, so a login puts no window on the screen),
    /// and that a path with an ampersand in it does not produce a plist launchd
    /// cannot read. Only a Mac runs this test - the module is compiled for macOS
    /// only - but every host compiles it.
    #[test]
    fn agent_plist_is_the_documented_job_and_escapes_the_path() {
        let xml = agent_plist(Path::new(
            "/Users/Kim & Sons/MonSwitch.app/Contents/MacOS/monswitch",
        ));
        assert!(xml.contains(&format!("<string>{AGENT_LABEL}</string>")));
        assert!(xml.contains(
            "<string>/Users/Kim &amp; Sons/MonSwitch.app/Contents/MacOS/monswitch</string>"
        ));
        // The executable and its argument are two entries of one array, in that
        // order: launchd runs `argv[0] argv[1]`, so a flag glued to the path would
        // name a file that does not exist.
        assert!(
            xml.contains("monswitch</string>\n\t\t<string>--tray</string>\n\t</array>"),
            "the agent has to start the binary with --tray"
        );
        assert!(xml.contains("<key>RunAtLoad</key>\n\t<true/>"));
        assert!(xml.contains("<key>KeepAlive</key>\n\t<true/>"));
        // Balanced, because `plutil -lint` is the only other thing that would say
        // so, and it is not on this host.
        for tag in ["dict", "array", "key", "string"] {
            assert_eq!(
                xml.matches(&format!("<{tag}>")).count(),
                xml.matches(&format!("</{tag}>")).count(),
                "unbalanced <{tag}>"
            );
        }
        // The root element carries the version attribute, so it is checked by hand.
        assert!(xml.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n"));
        assert!(xml.contains("<plist version=\"1.0\">\n<dict>"));
        assert!(xml.ends_with("</dict>\n</plist>\n"));
    }
}
