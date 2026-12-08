//! The Windows settings dialog, the tray icon and the message pump that drives
//! both.
//!
//! One thread owns everything the user can touch: the dialog is modeless
//! (`CreateDialogParamW`) and the tray icon's clicks are posted to that same
//! window, so a single `GetMessage` loop serves both.
//!
//! There is no status text. Progress is drawn inside the control that is waiting
//! (`reading…` as the monitor combo's only item, `could not read` when the read
//! failed) and anything the user has to act on is a modal dialog, because the
//! window is otherwise only ever looked at, not read.
//!
//! `WM_CLOSE` (the caption's X) asks and then quits; Esc and minimise only hide,
//! which is what keeps the hotkey and the tray item alive.
//!
//! Where the exe lives is not this window's business: `MonSwitch.exe /install`
//! copies it to `%LOCALAPPDATA%\Programs\MonSwitch`, points the login entry at
//! the copy and puts a Start-menu entry beside it, and `/uninstall` takes that
//! apart. Per-user only: no elevation, no MSI, nothing machine-wide. The whole
//! installer lives in `install.rs`, which owns the Run-key helpers this file's
//! **Start with Windows** checkbox reads and writes through.
//!
//! DDC/CI is why there are job threads: a capability-string read costs hundreds
//! of milliseconds per monitor and a VCP write can block for a second on a panel
//! that has stopped answering, so no `ddc::` call ever runs on the UI thread. A
//! worker drops its result in a shared queue and posts `WM_APP + 2`; the dialog
//! procedure is the only reader of that queue, which is what keeps `App` itself
//! free of locks and of `Send` bounds.
//!
//! The desk is read once. The dialog used to start two jobs the moment it opened,
//! one for the monitor combo and one for the input fields, and each of them
//! enumerated the desk and read every panel's capability string - twice over, in
//! series behind the one hardware lock - before the first switch had landed.
//! `read_desk` is the single sweep that answers both controls, and the panel it
//! picked goes to the hotkey, whose first press used to read the desk a third
//! time for itself.

// Edition 2024 asks for an `unsafe { }` around every unsafe call. This module is
// Win32 from end to end: the calls take window handles that outlive the frame and
// pointers into buffers the same frame owns, which is what each function here
// already states as its precondition. Repeating the block sixty times would
// restate the same claim sixty times, so it is made once instead.
#![allow(unsafe_op_in_unsafe_fn)]

use crate::install::{autostart_path, clear_autostart, exe_path, run_command_for, set_autostart};
use crate::{ddc, hotkey, log, parse_num};
use anyhow::{Result, anyhow};
use monswitch::config::{self, Config, LoadStatus};
use monswitch::keycombo::KeyCombo;
use monswitch::vesa;
use std::mem;
use std::os::raw::c_int;
use std::path::Path;
use std::ptr;
use std::sync::{Arc, Mutex};
use windows_sys::Win32::Foundation::{
    ERROR_ALREADY_EXISTS, FALSE, GetLastError, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, TRUE,
    WPARAM,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::CreateMutexW;
use windows_sys::Win32::UI::Controls::{
    BST_CHECKED, BST_UNCHECKED, CB_SETCUEBANNER, ICC_STANDARD_CLASSES, INITCOMMONCONTROLSEX,
    InitCommonControlsEx,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, VK_BACK, VK_CONTROL, VK_DELETE, VK_DOWN, VK_END, VK_ESCAPE, VK_F1, VK_F24,
    VK_HOME, VK_INSERT, VK_LEFT, VK_LSHIFT, VK_LWIN, VK_MENU, VK_NEXT, VK_OEM_1, VK_OEM_2,
    VK_OEM_3, VK_OEM_4, VK_OEM_5, VK_OEM_6, VK_OEM_7, VK_OEM_COMMA, VK_OEM_MINUS, VK_OEM_PERIOD,
    VK_OEM_PLUS, VK_PRIOR, VK_RETURN, VK_RIGHT, VK_RMENU, VK_RWIN, VK_SHIFT, VK_SPACE, VK_TAB,
    VK_UP,
};
use windows_sys::Win32::UI::Shell::{
    DefSubclassProc, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIM_ADD, NIM_DELETE,
    NIM_MODIFY, NIM_SETVERSION, NOTIFY_ICON_MESSAGE, NOTIFYICON_VERSION, NOTIFYICONDATAW,
    SetWindowSubclass, Shell_NotifyIconW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, BM_GETCHECK, BM_SETCHECK, CB_ADDSTRING, CB_GETCURSEL, CB_RESETCONTENT,
    CB_SETCURSEL, CBN_SELCHANGE, CreateDialogParamW, CreatePopupMenu, DLGC_WANTALLKEYS,
    DestroyMenu, DestroyWindow, DispatchMessageW, FindWindowW, GetCursorPos, GetDlgItem,
    GetDlgItemTextW, GetMessageW, GetParent, GetWindowLongPtrW, HMENU, IDCANCEL, IDYES,
    IsDialogMessageW, IsIconic, LoadIconW, MB_ICONERROR, MB_ICONQUESTION, MB_OK, MB_YESNO,
    MF_SEPARATOR, MF_STRING, MSG, MessageBoxW, PostMessageW, PostQuitMessage, SC_MINIMIZE, SW_HIDE,
    SW_RESTORE, SW_SHOW, SWP_NOACTIVATE, SWP_NOZORDER, SendDlgItemMessageW, SendMessageW,
    SetDlgItemTextW, SetForegroundWindow, SetWindowLongPtrW, SetWindowPos, ShowWindow,
    TPM_RETURNCMD, TPM_RIGHTBUTTON, TRACK_POPUP_MENU_FLAGS, TrackPopupMenu, TranslateMessage,
    WINDOW_LONG_PTR_INDEX, WM_APP, WM_CLOSE, WM_COMMAND, WM_CONTEXTMENU, WM_DESTROY, WM_DPICHANGED,
    WM_GETDLGCODE, WM_INITDIALOG, WM_KEYDOWN, WM_KILLFOCUS, WM_LBUTTONDBLCLK, WM_NCDESTROY,
    WM_NEXTDLGCTL, WM_NULL, WM_RBUTTONUP, WM_SETFOCUS, WM_SYSCOMMAND, WM_SYSKEYDOWN,
};
use windows_sys::core::{PCWSTR, PWSTR};

/// The ids below are the ones in `windows/monswitch.rc`. The template numbers its
/// controls and Rust asks for them by the same number at runtime, so a mismatch
/// compiles cleanly and then silently drives the wrong control: change the two
/// files together.
const IDD_MAIN: u16 = 101;
const IDI_APP: u16 = 102;
const IDC_MONITOR: c_int = 1001;
const IDC_CURRENT: c_int = 1002;
const IDC_TARGET: c_int = 1003;
const IDC_HOTKEY: c_int = 1004;
const IDC_SAVE: c_int = 1007;
const IDC_RESET: c_int = 1008;
const IDC_AUTOSTART: c_int = 1011;

/// The tray icon's callback; its `lParam` carries the mouse message.
const WM_TRAY: u32 = WM_APP + 1;
/// A job thread finished and left its result in `App::jobs`.
const WM_JOBS: u32 = WM_APP + 2;
/// A second launch asked this, the first instance, to show its window.
const WM_SHOW_SETTINGS: u32 = WM_APP + 3;
/// The tray menu's "Switch now", routed here so the click handler stays trivial.
const WM_SWITCH_NOW: u32 = WM_APP + 4;

/// Tray menu commands, above the control-id range so the two can never collide.
const IDM_SETTINGS: usize = 2001;
const IDM_SWITCH: usize = 2002;
const IDM_QUIT: usize = 2003;

/// `DWLP_USER` from WinUser.h: the dialog's own slot inside the bytes the dialog
/// class reserves, after `DWLP_MSGRESULT` and `DWLP_DLGPROC`, both pointer sized.
/// windows-sys exports only the first of the three, so the offset is spelled out
/// from the header's formula instead of hard-coding a value that is only right on
/// one of the two architectures.
const DWLP_USER: WINDOW_LONG_PTR_INDEX = (2 * mem::size_of::<isize>()) as WINDOW_LONG_PTR_INDEX;

/// Identifies our icon to the shell. One icon per window, so the number is a
/// formality - but it has to match between the add and the delete.
const TRAY_ID: u32 = 1;

/// Token for the one subclassed control.
const HOTKEY_SUBCLASS: usize = 1;

/// What a control says while its read is in flight, and what it says when the read
/// came back with nothing. There is no status line to write either of them in, so
/// the control that owes the user an answer is the one that carries the news, and a
/// failed read says so in the field it could not fill rather than in a dialog the
/// user would have to dismiss before seeing anything.
///
/// The target control names what it is waiting for: the capability read behind it
/// retries up to three times, so on a flaky panel the wait for the input list runs
/// to seconds, and plain `reading…` on both controls at once says nothing about
/// which of them the user is looking at.
const READING: &str = "reading\u{2026}";
const READING_INPUTS: &str = "reading inputs\u{2026}";
const COULD_NOT_READ: &str = "could not read";

/// The tray balloon's text, shown once, the first time the window is minimised.
/// The window vanishing with no explanation is what makes a user think the app has
/// stopped, and this is the only channel a hidden tray app has left.
const BALLOON_TEXT: &str = "Still running in the tray";

/// Window title, caption and tray tooltip, and the title of every dialog this file
/// puts up. The second instance finds the running one by this text, so it is a
/// contract with `FindWindowW` as much as a label - and `install.rs` uses the same
/// search to tell whether a copy is running elsewhere before it prints that the
/// installed one will take over later.
pub(crate) const APP_TITLE: &str = "MonSwitch";

/// Single-instance lock name. `Local\` is per-session on purpose: two users on
/// one machine each own a keyboard, so each gets to own a monswitch. The handle
/// is deliberately never closed: letting go of it mid-run would allow a second
/// copy beside this one, and process exit takes it back.
const INSTANCE_MUTEX: &str = "Local\\monswitch";

/// What a finished job brought back. The `String` errors are formatted with
/// `{:#}` by the worker, because the UI thread must be able to show a DDC failure
/// without knowing anything about the layer that produced it.
enum JobResult {
    /// The current input and the declared input list of one monitor.
    Targets(Result<ddc::Targets, String>),
    /// The one sweep of the desk: every monitor's line for the combo, and the
    /// chosen monitor's readings with the panel position the hotkey caches.
    Desk(Result<ddc::Desk, String>),
    /// "Switch now" wrote, or failed to write, the configured input. The `Ok`
    /// value is the panel the write landed on, in the same words `list` prints.
    Applied(Result<String, String>),
}

/// Everything the dialog owns: one of these, boxed, reached through the pointer
/// stored in `DWLP_USER` between `WM_INITDIALOG` and `WM_NCDESTROY`. There is no
/// global, so a second dialog cannot exist by accident and no callback can be
/// handed a stale pointer without the null check catching it.
struct App {
    /// The live hotkey registration. Created before the dialog: the UI can only
    /// offer what the controller can honour.
    hotkeys: hotkey::HotkeyController,
    /// What the controls stand for, including a monitor chosen but not saved.
    cfg: Config,
    /// What is on disk and registered: the state a failed save rolls back to.
    saved_cfg: Config,
    /// Has the tray balloon been shown yet? Only the first minimise explains
    /// itself: by the second one the user knows where the window goes, and a
    /// notification on every hide is how an app gets its notifications turned off.
    ballooned: bool,
    /// The monitor combo's items, index for index.
    displays: Vec<ddc::DisplayEntry>,
    /// The last read of the monitor the combo names.
    targets: ddc::Targets,
    /// The one sweep of the desk this process has done, once it has answered.
    /// The controls are filled from here, and from the job that brings it, through
    /// the same `apply_desk` - so a sweep that finished while the window was closed
    /// is not a sweep the window has to pay for again to fill itself.
    desk: Option<ddc::Desk>,
    /// Is that sweep in flight? Two at once is the mistake this whole change is
    /// about not making: the sweep the login start began and the one a window shown
    /// a second later would queue behind it, both reading every panel's capability
    /// string. A window opened once the first has answered does read again - that
    /// is what a show is for, something was just plugged in - and its result
    /// replaces the stored one.
    desk_reading: bool,
    /// A combo the user captured and has not saved yet.
    capture: Option<KeyCombo>,
    /// Results waiting for the UI thread. A queue rather than a one-slot cell
    /// because a sweep and a target read legitimately overlap (picking another
    /// monitor while a refresh is in flight), and one slot would let the second
    /// overwrite the first before anyone looked at either.
    jobs: Arc<Mutex<Vec<JobResult>>>,
}

impl App {
    /// `WM_INITDIALOG`: take the capture field's keys, show what the config says,
    /// then read the desk. The read is a job, so the dialog paints before it
    /// answers.
    unsafe fn init(&mut self, dialog: HWND) {
        // The reference data is this box's address, which is how the subclass
        // reaches the hotkey controller without a global.
        SetWindowSubclass(
            GetDlgItem(dialog, IDC_HOTKEY),
            Some(hotkey_subclass),
            HOTKEY_SUBCLASS,
            self as *mut App as usize,
        );
        self.fill_hotkey(dialog);
        // The target field's hint, for the case `fill_targets` cannot fill a list:
        // a panel whose capability string could not be read gets an empty field, and
        // an empty field has to say what shape the answer takes. `TRUE` keeps it
        // visible while the field has the focus, so the hint is still there when the
        // user clicks into it to type, and it goes the moment there is text.
        let hint = wide(vesa::TYPED_HINT);
        SendDlgItemMessageW(
            dialog,
            IDC_TARGET,
            CB_SETCUEBANNER,
            TRUE as WPARAM,
            hint.as_ptr() as LPARAM,
        );
        // What the OS says, not what the config says: the box reflects
        // `HKCU\...\Run`, and Save is what changes it.
        fill_autostart(dialog);
        // Nothing is shown for the target yet: with no read in hand there is no list
        // to fill and no number this app can claim about the panel, so the field is
        // empty and carries its hint, and the current input says unknown. A monitor
        // that never answers leaves exactly that behind, which is the dialog admitting
        // it did not read anything. The monitor combo is left empty on purpose for the
        // same reason - its entries are what the read is for.
        self.fill_targets(dialog);
        // The one sweep of the desk, on this message and no earlier: the dialog is
        // created at launch even on a `--tray` start (`run` only decides whether to
        // show it), so this is where a login start's read begins, and the hotkey's
        // cache is seeded from its answer whether or not the window is ever opened.
        // A sweep that has already answered fills the controls instead of being
        // asked twice, and one still in flight is waited for rather than doubled.
        match self.desk.take() {
            // A sweep that answered while the dialog was not there to show it:
            // put it back and fill from it. `Desk` holds the refusal, which is not
            // clonable, so it is moved out and in again rather than copied.
            Some(desk) => {
                self.apply_desk(dialog, &desk);
                self.desk = Some(desk);
            }
            // Nothing in flight and nothing read: this start's sweep begins here.
            None if !self.desk_reading => read_desk(self, dialog),
            None => {}
        }
    }

    /// Push a finished sweep into everything it is for: the combo's items, the
    /// target control, and the hotkey's cached panel. The caller owns the storing
    /// of the sweep itself, because it arrives by value and has to be kept.
    ///
    /// One path for both ways a desk arrives - straight out of the job queue, and
    /// out of `App` when a dialog is built after the sweep answered - so the two
    /// cannot leave the controls saying different things about the same reads.
    unsafe fn apply_desk(&mut self, dialog: HWND, desk: &ddc::Desk) {
        self.displays = desk.entries.clone();
        match &desk.chosen {
            Ok(chosen) => {
                self.targets = chosen.targets.clone();
                // The press that follows writes to the panel this sweep found,
                // instead of reading the desk to work out which one that is. The
                // handler still checks the pattern against the config, so a panel
                // picked since the sweep costs its own read rather than a write to
                // the wrong screen.
                self.hotkeys.seed(chosen.resolved.clone());
            }
            // The desk refused to name a panel - more than one declares inputs, or
            // more than one answers input select - and the sweep is still the
            // answer the window needs: the combo it just filled is where the user
            // picks the panel the refusal is asking for. The target control keeps
            // the empty-but-editable state it was built in, with no list and no
            // claim about the current input, because nothing was chosen to read.
            Err(e) => log(&format!("could not choose the monitor: {e}")),
        }
        self.fill_monitors(dialog);
        self.fill_targets(dialog);
    }

    /// Fill the monitor combo, selecting the panel the config names.
    unsafe fn fill_monitors(&mut self, dialog: HWND) {
        // Entries this method added itself, not the enumeration: a refresh that
        // reuses the list (Reset) would otherwise append another copy of each.
        self.displays
            .retain(|d| d.label != ddc::AUTO_LABEL && !d.label.ends_with(" (not connected)"));

        // Nothing on this machine has a unique name (the WinAPI backend reports
        // every panel as "Generic PnP Monitor") and no id tells them apart either,
        // so a saved pattern is worth nothing here and `None` is all there is to
        // save. `ddc::find_monitor` then drives the one panel that answers - and
        // refuses the desk when more than one does, because picking a panel the user
        // has not chosen is the one thing this app must never do.
        let nameable = self.displays.iter().any(|d| d.pattern.is_some());
        if !nameable {
            self.cfg.monitor = None;
            self.displays.push(ddc::DisplayEntry {
                label: ddc::AUTO_LABEL.to_string(),
                pattern: None,
            });
        }

        // A `monitor` that matches nothing on the wire (that panel is switched
        // off) in a setup where names do work still has to survive a Save, so it
        // gets an entry of its own rather than being replaced by whatever happens
        // to be connected.
        if nameable
            && let Some(pattern) = self.cfg.monitor.as_deref()
            && !self.displays.iter().any(|d| matches_pattern(pattern, d))
        {
            self.displays.push(ddc::DisplayEntry {
                label: format!("{pattern} (not connected)"),
                pattern: Some(pattern.to_string()),
            });
        }

        SendDlgItemMessageW(dialog, IDC_MONITOR, CB_RESETCONTENT, 0, 0);
        for entry in &self.displays {
            let label = wide(&entry.label);
            SendDlgItemMessageW(
                dialog,
                IDC_MONITOR,
                CB_ADDSTRING,
                0,
                label.as_ptr() as LPARAM,
            );
        }
        // `CB_SETCURSEL` sends no notification, so pre-selecting cannot be
        // mistaken for a choice: `monitor` stays as the file has it until the
        // user picks something.
        let selected = self
            .cfg
            .monitor
            .as_deref()
            .and_then(|pattern| {
                self.displays
                    .iter()
                    .position(|d| matches_pattern(pattern, d))
            })
            // Nothing the file names is on the wire. When no panel here has a
            // unique name either, the auto entry is what Save writes, so that is
            // what the combo shows.
            .or_else(|| self.displays.iter().position(|d| d.pattern.is_none()))
            // With one panel, show it: "whichever single monitor is there" means
            // this one today.
            .or_else(|| (self.displays.len() == 1).then_some(0));
        if let Some(idx) = selected {
            SendDlgItemMessageW(dialog, IDC_MONITOR, CB_SETCURSEL, idx as WPARAM, 0);
        }
    }

    /// The current input as text, and the input list the monitor declared.
    unsafe fn fill_targets(&mut self, dialog: HWND) {
        let current = match self.targets.current {
            Some(value) => vesa::describe(value),
            // A panel that will not say which input it is on is a normal panel,
            // not a failed read. It is also not the config's own target: showing
            // that would be claiming the monitor is already on what the user only
            // asked it to become.
            None => "unknown".to_string(),
        };
        let current = wide(&current);
        SetDlgItemTextW(dialog, IDC_CURRENT, current.as_ptr());

        let target = self.cfg.target_input;
        // Only what this panel declared, and nothing else. A capability read that
        // failed, or a string that declares no `60(...)`, leaves the list empty: a
        // list of every MCCS input is a claim about a monitor this app failed to
        // ask, and a wrong list on a dropdown is worse than an empty field. The
        // saved value is never appended as an extra item either - a number left
        // over from an old experiment must not reappear as if the monitor offered
        // it. The field is editable and Save takes any number in it, so the value
        // off the panel's own OSD is still one keystroke away, and the cue banner
        // set in `init` spells out the form.
        let items: Vec<u16> = self.targets.values.iter().map(|v| *v as u16).collect();
        // `CB_RESETCONTENT` clears the items and the field's text together, so a
        // panel that no longer declares inputs cannot leave last read's number in
        // the edit looking like something the user picked.
        SendDlgItemMessageW(dialog, IDC_TARGET, CB_RESETCONTENT, 0, 0);
        for value in &items {
            let label = wide(&vesa::describe(*value));
            SendDlgItemMessageW(
                dialog,
                IDC_TARGET,
                CB_ADDSTRING,
                0,
                label.as_ptr() as LPARAM,
            );
        }
        // An item is selected only when the panel declares that value. Otherwise
        // the saved number shows as the edit's own decimal text - visible, and
        // exactly what Save parses back out of the field. `0` stays blank: it
        // means unset and Save refuses it.
        match items.iter().position(|value| *value == target) {
            Some(idx) => {
                SendDlgItemMessageW(dialog, IDC_TARGET, CB_SETCURSEL, idx as WPARAM, 0);
            }
            None if target != 0 => {
                let text = wide(&vesa::describe(target));
                SetDlgItemTextW(dialog, IDC_TARGET, text.as_ptr());
            }
            None => {}
        }
    }

    /// The hotkey field: the captured combo if there is one, the config's
    /// otherwise, in the short `Ctrl+Alt+M` form the eye can check.
    unsafe fn fill_hotkey(&mut self, dialog: HWND) {
        let shown = match &self.capture {
            Some(combo) => combo.display(),
            None => combo_text(&self.cfg.hotkey),
        };
        let shown = wide(&shown);
        SetDlgItemTextW(dialog, IDC_HOTKEY, shown.as_ptr());
    }
}

/// The dialog, the tray icon and the pump. Returns when the user quits - the
/// caption's X after asking, or the tray menu without asking - or straight away if
/// another MonSwitch is already running.
///
/// `start_hidden` is what the login entry passes (`--tray`): a thing that starts
/// itself at every login has no business covering the screen. A double-clicked
/// binary opens the window, because that is what clicking an icon means.
pub fn run(start_hidden: bool) -> Result<()> {
    unsafe {
        // Before anything visible: a second copy would register the same hotkey,
        // fail, and leave a phantom process beside the one that works.
        if second_instance() {
            log("another monswitch is running; asked it to show its window");
            return Ok(());
        }

        // The combo boxes and edits are common controls. Without this the window
        // classes do not exist and `CreateDialogParamW` fails on the template.
        let common = INITCOMMONCONTROLSEX {
            dwSize: mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_STANDARD_CLASSES,
        };
        if InitCommonControlsEx(&common) == FALSE {
            return startup_error("could not initialise the common controls (comctl32)");
        }

        // No manager means no hotkey ever, which is no app at all: this is the
        // one startup failure that cannot be reported in the window, because
        // there would be nothing left to show it in.
        let mut hotkeys = match hotkey::HotkeyController::new() {
            Ok(controller) => controller,
            Err(e) => {
                return startup_error(&format!("could not take over the hotkey keys: {e:#}"));
            }
        };
        // Why the hotkey does not work yet, in the words a dialog says out loud.
        // Empty means the app came up healthy and the window has nothing to
        // apologise for.
        let (cfg, mut problem) = match config::load_status() {
            LoadStatus::Ok(cfg) => (cfg, String::new()),
            // Neither of these has a usable combo, so the hotkey is left
            // unregistered rather than failing startup: the window is the fix.
            LoadStatus::Missing(path) => (
                Config::default(),
                format!(
                    "no config at {} yet - pick an input and press Save",
                    path.display()
                ),
            ),
            // The serde message already names the key that broke.
            LoadStatus::Invalid(path, msg) => {
                (Config::default(), format!("{}: {msg}", path.display()))
            }
        };
        // The template ships `target_input = 0x00`, which the CLI refuses to
        // switch with. Grabbing a global hotkey for a config that cannot do
        // anything is worse than showing the window and saying why.
        if problem.is_empty() && cfg.target_input == 0 {
            problem = "target_input is 0: pick the input the other machine uses".to_string();
        }
        // Registering is for a config that parsed and has a target; anything else
        // has nothing for the key to do.
        if problem.is_empty()
            && let Err(e) = hotkeys.apply(&cfg.hotkey)
        {
            problem = e.to_string();
        }
        // Unconditional, and after the registration so the line says what the app
        // actually came up as: an empty problem is a healthy start, anything else
        // is the reason the key does nothing, and `apply` has already logged the
        // combo it took or the one it refused. Without this a start that went wrong
        // in a way the window never showed leaves no trace at all.
        log(&format!("starting: {problem}"));
        let saved_cfg = cfg.clone();

        let app = Box::into_raw(Box::new(App {
            hotkeys,
            cfg,
            saved_cfg,
            ballooned: false,
            displays: Vec::new(),
            targets: ddc::Targets::default(),
            // Nothing has been swept and nothing is sweeping: `WM_INITDIALOG`, sent
            // by the creation below, is what starts the one sweep of this process.
            desk: None,
            desk_reading: false,
            capture: None,
            jobs: Arc::new(Mutex::new(Vec::new())),
        }));

        let instance = GetModuleHandleW(ptr::null()) as HINSTANCE;
        // `WM_INITDIALOG` is the only message that carries this pointer, and it
        // puts it in `DWLP_USER` (see `dialog_proc`), which is what saves every
        // other callback from needing a static.
        let dialog = CreateDialogParamW(
            instance,
            makeintresource(IDD_MAIN),
            ptr::null_mut(),
            Some(dialog_proc),
            app as LPARAM,
        );
        if dialog.is_null() {
            drop(Box::from_raw(app));
            return startup_error("could not create the settings dialog");
        }

        // The tray item is not decoration: the window is meant to be closed most
        // of the time, and without the icon there is no way back into it and no
        // way out of the process. That is a failed start, not a lesser one.
        if !tray_icon(dialog, NIM_ADD) {
            DestroyWindow(dialog);
            return startup_error("could not add the tray icon");
        }

        // The window opens unless a login start asked for the tray, and it also
        // opens on a setup that needs the user whatever started it. The reason
        // goes in a dialog rather than a line of text: with no status control
        // left, a sentence the window cannot show is a sentence nobody reads.
        if !start_hidden || !problem.is_empty() {
            show_settings(dialog);
            if !problem.is_empty() {
                error_dialog(dialog, &problem);
            }
        }
        pump_messages(dialog);
        Ok(())
    }
}

/// True when another monswitch already holds [`INSTANCE_MUTEX`], after asking it
/// to show its window. The handle is deliberately never closed on the way out:
/// letting go of it while this process runs would allow a third copy beside it,
/// and process exit closes it for us.
unsafe fn second_instance() -> bool {
    let name = wide(INSTANCE_MUTEX);
    let mutex = CreateMutexW(ptr::null(), TRUE, name.as_ptr());
    // A null handle is some other failure (a denied kernel object, no memory):
    // starting anyway beats refusing to run over a lock we could not read. The
    // value of `GetLastError` is only meaningful here, immediately after the call.
    if mutex.is_null() || GetLastError() != ERROR_ALREADY_EXISTS {
        return false;
    }
    // The dialog exists under this caption even while hidden, so the running
    // instance is findable whatever it is doing. The window class is `#32770`,
    // shared with every dialog in the world, so the title is the only key.
    let title = wide(APP_TITLE);
    let other = FindWindowW(ptr::null(), title.as_ptr());
    if other.is_null() {
        // Held by a process that is still starting or already closing. It owns
        // the hotkey, so this one must not take a second registration.
        log("monswitch is starting or stopping elsewhere; leaving it alone");
    } else {
        PostMessageW(other, WM_SHOW_SETTINGS, 0, 0);
    }
    true
}

/// `GetMessage`/`DispatchMessage`, with `IsDialogMessageW` first: a modeless
/// dialog gets its Tab order, its arrow keys and its default-button Enter from
/// that call and from nowhere else.
unsafe fn pump_messages(dialog: HWND) {
    let mut msg = MSG::default();
    loop {
        // A null window means "every message this thread has", which covers the
        // tray and job posts as well as the dialog's own input.
        let got = GetMessageW(&mut msg, ptr::null_mut(), 0, 0);
        if got == 0 {
            return; // WM_QUIT, which only the tray menu's Quit posts.
        }
        if got < 0 {
            // A pump that cannot read its own queue is not recoverable, and
            // GetLastError here would describe the bad pointer, not a cause.
            log("GetMessage failed; exiting");
            return;
        }
        if IsDialogMessageW(dialog, &msg) == FALSE {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

/// The dialog procedure. `TRUE` says "handled"; everything left alone goes to the
/// dialog manager, which is what keeps keyboard navigation and the default button
/// working without this file implementing them.
unsafe extern "system" fn dialog_proc(
    dialog: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_INITDIALOG {
        // The state arrives on this message and no other, and it has to be
        // reachable before a single control can be touched.
        SetWindowLongPtrW(dialog, DWLP_USER, lparam);
        (&mut *app_of(dialog)).init(dialog);
        // TRUE: let the dialog manager choose the initial focus.
        return TRUE as LRESULT;
    }

    match msg {
        WM_COMMAND => command(dialog, wparam),
        WM_TRAY => tray_click(dialog, lparam),
        WM_JOBS => {
            // The dialog for a switch that failed is put up after `App` is out of
            // the picture, as everywhere else in this file.
            report(
                dialog,
                app_mut(dialog).and_then(|app| job_done(app, dialog)),
            );
            TRUE as LRESULT
        }
        WM_SHOW_SETTINGS => {
            show_settings(dialog);
            // Reading again on show is the difference between a dialog that
            // reflects the desk and one that remembers it: the usual reason to
            // open it is that something was just plugged in or switched. One
            // sweep does that now, where it used to take two - and a show that
            // lands while the launch sweep is still waiting on a panel is served
            // by the sweep that is already running, because a second one would
            // answer the same questions in the same order. The login entry is
            // deliberately not re-read here: it is read once at
            // `WM_INITDIALOG`, and an unticked-but-unsaved box then survives a
            // hide/show like an unsaved edit does.
            if let Some(app) = app_mut(dialog) {
                read_desk(app, dialog);
            }
            TRUE as LRESULT
        }
        WM_SWITCH_NOW => {
            report(
                dialog,
                app_mut(dialog).and_then(|app| switch_now(app, dialog)),
            );
            TRUE as LRESULT
        }
        // The window just moved to a monitor with a different scale. Windows hands
        // over the rectangle the window should occupy at the new scale; taking it
        // is the whole protocol. Without this the dialog keeps the pixel size it
        // was created at and the layout crowds on a denser screen.
        WM_DPICHANGED => {
            let suggested = lparam as *const RECT;
            if !suggested.is_null() {
                let r = *suggested;
                SetWindowPos(
                    dialog,
                    ptr::null_mut(),
                    r.left,
                    r.top,
                    r.right - r.left,
                    r.bottom - r.top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            // 0 is also FALSE by the dialog convention, so the dialog manager runs
            // its own default handling for the message after our resize: nothing is
            // swallowed, and a second resize to the same rectangle is a no-op.
            0
        }
        // Minimise goes to the tray, not to the taskbar. The style has
        // `WS_MINIMIZEBOX`, so the caption draws the button, but this window is a
        // drawer on a tray icon: a taskbar button for a window that is meant to be
        // closed most of the time is the clutter the user asked us not to have. The
        // first one of these explains itself from the tray, because a window that
        // vanishes on a click looks exactly like an app that stopped. Only
        // `SC_MINIMIZE` is taken - the mask drops the low four bits, which carry the
        // click's coordinates for some system commands - and everything else,
        // `SC_CLOSE` included, still goes to the dialog manager's default handling.
        WM_SYSCOMMAND if (wparam as u32) & 0xFFF0 == SC_MINIMIZE => {
            // The borrow ends before anything is shown: `hide` may bring a hotkey
            // error back, and a dialog shown while `App` is borrowed can re-enter
            // this same window with the borrow still live.
            report(
                dialog,
                app_mut(dialog).and_then(|app| hide(app, dialog, true)),
            );
            TRUE as LRESULT
        }
        // The X quits, after asking: the tray icon is the only way back, and an app
        // that hides on a click of the X while its owner is looking for the Close
        // button is the thing the user complained about. `DestroyWindow` is what
        // removes the icon, frees the state and ends the pump, in that order, and
        // nothing else owns `WM_CLOSE`: Esc and minimise still only hide.
        WM_CLOSE => {
            let text = wide(&format!("Quit {APP_TITLE}?"));
            let title = wide(APP_TITLE);
            if MessageBoxW(
                dialog,
                text.as_ptr(),
                title.as_ptr(),
                MB_YESNO | MB_ICONQUESTION,
            ) == IDYES
            {
                DestroyWindow(dialog);
            }
            TRUE as LRESULT
        }
        WM_DESTROY => {
            // Just the icon: the shell holds no pointer to our state, but the
            // icon must stop pointing at a window that is going away.
            tray_icon(dialog, NIM_DELETE);
            FALSE as LRESULT
        }
        // The state is freed here rather than at `WM_DESTROY` because destroying a
        // window destroys its children afterwards, and the capture field's
        // subclass answers `WM_KILLFOCUS` from that teardown. Freeing first would
        // hand that callback a dangling pointer. `FALSE` so the dialog manager
        // still gets the message and frees what it keeps in the extra bytes.
        WM_NCDESTROY => {
            drop(Box::from_raw(app_of(dialog)));
            // Nothing can legitimately read this again, but nulling it turns a
            // future mistake into a dropped message instead of a use-after-free.
            SetWindowLongPtrW(dialog, DWLP_USER, 0);
            PostQuitMessage(0);
            FALSE as LRESULT
        }
        _ => FALSE as LRESULT,
    }
}

/// `WM_COMMAND`: the buttons by id, the monitor combo by its notification.
unsafe fn command(dialog: HWND, wparam: WPARAM) -> LRESULT {
    let id = (wparam & 0xFFFF) as c_int;
    let code = (wparam >> 16) as u32;

    // Each arm hands back the one sentence the user has to read, and it is put up
    // as a dialog after the borrow below is gone: `MessageBoxW` runs its own message
    // loop, so a `WM_JOBS` or a second click handled inside that loop would find
    // `App` borrowed twice if the box were shown from the arm itself.
    let problem = if id == IDC_RESET {
        // The prompt runs before `App` is borrowed at all: a Quit handled inside
        // that loop frees the state, and `app_mut` afterwards is what notices.
        let text = wide(&format!(
            "Reset {APP_TITLE} to its default settings? Your current config is replaced."
        ));
        let title = wide(APP_TITLE);
        if MessageBoxW(
            dialog,
            text.as_ptr(),
            title.as_ptr(),
            MB_YESNO | MB_ICONQUESTION,
        ) == IDYES
        {
            app_mut(dialog).and_then(|app| reset(app, dialog))
        } else {
            None
        }
    } else {
        // Nothing below pumps messages while `app` is alive: the dialogs this match
        // hands back are shown after it, by the caller.
        match (id, code) {
            (IDC_SAVE, _) => app_mut(dialog).and_then(|app| save(app, dialog)),
            // Esc puts the window away. The X is `WM_CLOSE` and quits; a key that
            // ended the process from inside a text field would be a trap.
            (IDCANCEL, _) => app_mut(dialog).and_then(|app| hide(app, dialog, false)),
            // Another monitor is another input list, so the two reads that fill
            // that control are done again. The combo's items are not: the sweep
            // that filled them named every panel here already.
            (IDC_MONITOR, CBN_SELCHANGE) => {
                if let Some(app) = app_mut(dialog) {
                    let idx = SendDlgItemMessageW(dialog, IDC_MONITOR, CB_GETCURSEL, 0, 0);
                    if let Some(entry) =
                        (idx >= 0).then(|| app.displays.get(idx as usize)).flatten()
                    {
                        // `None` is a real choice: the panels here cannot be told
                        // apart by name, so the config saves nothing and
                        // `find_monitor` probes.
                        app.cfg.monitor = entry.pattern.clone();
                    }
                    read_targets(app, dialog);
                }
                None
            }
            _ => return FALSE as LRESULT,
        }
    };
    report(dialog, problem);
    TRUE as LRESULT
}

/// Write the controls to the config file, then put the captured combo on the
/// wire - or put both back. The file and the live registration must never
/// disagree: the worker that handles a press re-reads the file, so a config saved
/// with a hotkey that was refused would switch to a target the user never agreed
/// to.
///
/// Returns the sentence the user has to be told, in a dialog, by the caller. A
/// save that worked says nothing in the window: the hotkey field has changed, the
/// number is where they left it, and the log has the rest.
unsafe fn save(app: &mut App, dialog: HWND) -> Option<String> {
    let hotkey = match &app.capture {
        Some(combo) => combo.spec(),
        None => app.cfg.hotkey.clone(),
    };
    // The combo's text is either a picked item, which is the decimal value and
    // nothing else, or something the user typed: a decimal, or `0x` hex for the
    // one cross-checking the OSD. Either way a value that parses is used even when
    // it matches no item, because a panel knows inputs its capability string omits.
    let target = match control_text(dialog, IDC_TARGET)
        .split_whitespace()
        .next()
        .and_then(|token| parse_num(token).ok())
    {
        // 0 is the template's "not set yet"; the CLI refuses to switch with it.
        Some(0) => {
            return Some("0 means unset: pick the input to switch to".to_string());
        }
        Some(value) => value,
        None => {
            return Some(format!("target input: {}", vesa::TYPED_HINT));
        }
    };

    let next = Config {
        hotkey,
        target_input: target,
        monitor: app.cfg.monitor.clone(),
        // The dialog has no controls for these since the Advanced section went,
        // so Save writes back exactly what the file had: a hand-set `delay_ms`
        // or `[[pre_writes]]` survives every save from the window.
        delay_ms: app.cfg.delay_ms,
        pre_writes: app.cfg.pre_writes.clone(),
    };
    let path = config::config_path();
    if let Err(e) = config::save(&next) {
        return Some(format!("could not write {}: {e}", path.display()));
    }

    match app.hotkeys.apply(&next.hotkey) {
        Ok(()) => {
            let shown = combo_text(&next.hotkey);
            app.saved_cfg = next.clone();
            app.cfg = next;
            app.capture = None;
            app.fill_hotkey(dialog);
            // The login item follows the config onto disk - Save is the only
            // thing in this window that writes to the OS - and a failure there is
            // said and not fatal: the file is written and the hotkey is live, so
            // the save did happen. The registry write itself is a microsecond
            // system call, so unlike a DDC read it needs no job thread.
            log(&format!("saved: {shown} -> {}", vesa::describe(target)));
            match update_autostart(autostart_checked(dialog)) {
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
            app.cfg = app.saved_cfg.clone();
            app.capture = None;
            app.fill_hotkey(dialog);
            if let Err(rollback) = config::save(&app.saved_cfg) {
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

/// Rewrite the shipped template and read it back: the way out of a
/// hand-corrupted file without leaving the app. As in `save`, the answer is the
/// failure to show modally, and silence means it worked.
unsafe fn reset(app: &mut App, dialog: HWND) -> Option<String> {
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
    app.cfg = fresh.clone();
    app.saved_cfg = fresh.clone();
    app.capture = None;
    app.fill_hotkey(dialog);
    app.fill_monitors(dialog);
    app.fill_targets(dialog);
    // The template's combo is now the one the file names. If another app owns
    // those keys the template stays on disk - that is what a reset is for - but
    // the user is told the key is not live yet.
    if let Err(e) = app.hotkeys.apply(&fresh.hotkey) {
        return Some(format!("reset, but the hotkey is not live: {e}"));
    }
    let shown = combo_text(&fresh.hotkey);
    log(&format!(
        "reset the config to the template; {shown} is live"
    ));
    // The template names a monitor, so the input list has to be read again.
    read_targets(app, dialog);
    None
}

// ---- start with the OS ---------------------------------------------------

/// Is the box ticked right now? Read at Save, not tracked in `App`: the control
/// is the state, and the only thing that consumes it is the save that follows.
unsafe fn autostart_checked(dialog: HWND) -> bool {
    SendDlgItemMessageW(dialog, IDC_AUTOSTART, BM_GETCHECK, 0, 0) == BST_CHECKED as LRESULT
}

/// Put the box in the state the registry is in. The checkbox reports what
/// `HKCU\..\Run` holds rather than what the last session left behind, so an entry
/// written by another copy of monswitch, or by an earlier build of this one, shows
/// up as ticked instead of being silently rewritten on the next Save. (The
/// `shell:startup` shortcut the README used to recommend is a different mechanism
/// and reads as unchecked: the box reflects the key Save writes.)
unsafe fn fill_autostart(dialog: HWND) {
    let state = if autostart_enabled() {
        BST_CHECKED
    } else {
        BST_UNCHECKED
    };
    SendDlgItemMessageW(dialog, IDC_AUTOSTART, BM_SETCHECK, state as WPARAM, 0);
}

/// Does the Run entry name this executable? A value pointing at a different copy
/// reads as unchecked, and the next Save replaces it with the binary that is
/// actually running. A registry that cannot be read reads as unchecked too: the
/// box may be wrong about a key nobody could open, but Save still reports the real
/// reason when it tries to write, so nothing fails silently.
fn autostart_enabled() -> bool {
    let Ok(path) = exe_path() else {
        return false;
    };
    // The whole command, not just the path: an entry written by an older build
    // has no `--tray`, so the box reads unticked and Save replaces it with one
    // that does. A failed read is already said by `autostart_path`.
    autostart_path().as_deref() == Some(run_command_for(&path).as_str())
}

/// Add or remove monswitch's login entry, naming the running exe, in whichever
/// direction the box says - through the same helpers `/install` and `/uninstall`
/// write, so the slot, its value and whoever fills it cannot disagree. Only Save
/// calls this: everything else in this window writes on Save, so a tick the user
/// takes back before pressing the button never reaches the registry.
fn update_autostart(enable: bool) -> Result<()> {
    let exe = exe_path()?;
    if enable {
        set_autostart(Path::new(&exe), true)?;
    } else {
        clear_autostart()?;
    }
    Ok(())
}

/// Take everything the workers left behind and push it into the controls. The
/// whole queue goes at once, so a sweep and a target read finishing together both
/// reach the screen instead of the second message finding nothing to do.
///
/// Returns the switch failure, if one of the jobs was a switch that did not land:
/// that is an answer to something the user asked for, and the window may not be
/// open to hear it in, so it has to be a dialog. A read that failed is not: the
/// control it could not fill says so, and the reason goes to the log.
unsafe fn job_done(app: &mut App, dialog: HWND) -> Option<String> {
    let taken = mem::take(
        &mut *app
            .jobs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()),
    );
    let mut problem = None;
    for job in taken {
        match job {
            JobResult::Desk(Ok(desk)) => {
                // The sweep is the app's now: the next dialog fill can come from
                // here, and the hotkey has been seeded from inside `apply_desk`.
                app.desk_reading = false;
                app.apply_desk(dialog, &desk);
                app.desk = Some(desk);
            }
            JobResult::Desk(Err(e)) => {
                // Not a desk that could not be chosen between - a desk that was
                // not read at all. The combo says so, and the target control goes
                // back to the empty-but-editable state it had, because there is no
                // panel to have read anything about.
                app.desk_reading = false;
                log(&format!("could not read the monitors: {e}"));
                mark_monitors(dialog, COULD_NOT_READ);
                app.fill_targets(dialog);
            }
            JobResult::Targets(Ok(targets)) => {
                app.targets = targets;
                app.fill_targets(dialog);
            }
            JobResult::Applied(Ok(panel)) => {
                // The panel, in the log: two identical panels otherwise log exactly
                // the same sentence, and this is the line that says which screen
                // actually moved when the hotkey goes to the wrong one.
                let value = app.saved_cfg.target_input;
                log(&format!(
                    "switched input to {target} on {panel}",
                    target = vesa::describe(value),
                ));
            }
            JobResult::Targets(Err(e)) => {
                // The panel did not answer, not that it declared nothing: log it
                // and leave the control usable with the saved number, the same
                // three states the macOS window has. A modal here would interrupt
                // someone who only opened the window to change the hotkey.
                log(&format!("could not read the monitor: {e}"));
                app.fill_targets(dialog);
            }
            JobResult::Applied(Err(e)) => problem = Some(format!("switch failed: {e}")),
        }
    }
    problem
}

/// The tray callback. The low word of `lParam` is the mouse message: with the
/// version this app asks for (`NOTIFYICON_VERSION`, the one a balloon needs) the
/// shell puts the click there and the icon id in the high word. Only
/// `NOTIFYICON_VERSION_4` moves the click elsewhere, and that version is not used.
unsafe fn tray_click(dialog: HWND, lparam: LPARAM) -> LRESULT {
    match (lparam as u32) & 0xFFFF {
        // Windows 11 sends `WM_CONTEXTMENU` for a right click where older shells
        // sent `WM_RBUTTONUP`; only one of the two arrives per click, so the same
        // arm serves both without ever showing two menus.
        WM_RBUTTONUP | WM_CONTEXTMENU => {
            // The menu returns the chosen id instead of sending a `WM_COMMAND`,
            // which is what keeps menu ids out of the control-id space.
            match tray_menu(dialog) {
                // Posted rather than called: the menu has only just released the
                // mouse, and the work belongs to the normal turn of the loop.
                Some(IDM_SETTINGS) => {
                    PostMessageW(dialog, WM_SHOW_SETTINGS, 0, 0);
                }
                Some(IDM_SWITCH) => {
                    PostMessageW(dialog, WM_SWITCH_NOW, 0, 0);
                }
                Some(IDM_QUIT) => {
                    // Destroying the window is what removes the icon, frees the
                    // state and ends the pump, in that order.
                    log("quitting from the tray menu");
                    DestroyWindow(dialog);
                }
                // Dismissed without choosing, or the menu could not be built.
                _ => {}
            }
            TRUE as LRESULT
        }
        // A single left click does nothing: a tray icon that opens a window on a
        // click is a tray icon that opens a window by accident.
        WM_LBUTTONDBLCLK => {
            // Same route as the menu's Settings…, so "the window came up" has one
            // explanation rather than two.
            PostMessageW(dialog, WM_SHOW_SETTINGS, 0, 0);
            TRUE as LRESULT
        }
        _ => FALSE as LRESULT,
    }
}

/// Add (`NIM_ADD`), change (`NIM_MODIFY`) or remove (`NIM_DELETE`) the tray icon.
/// Each builds the descriptor from scratch: it is a few fields and a tooltip, and
/// caching it would only be another way for the calls to drift apart.
unsafe fn tray_icon(dialog: HWND, op: NOTIFY_ICON_MESSAGE) -> bool {
    // The exe's own icon resource, so the tray matches what Explorer shows for
    // the file and there is no second image to keep in step with the first.
    let hicon = LoadIconW(
        GetModuleHandleW(ptr::null()) as HINSTANCE,
        makeintresource(IDI_APP),
    );
    let mut icon = NOTIFYICONDATAW {
        cbSize: mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: dialog,
        uID: TRAY_ID,
        // Message, image and tooltip. `NIF_INFO` is deliberately absent here: it
        // belongs to the balloon call, and setting it on the add would put one up
        // at every login.
        uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
        uCallbackMessage: WM_TRAY,
        hIcon: hicon,
        ..Default::default()
    };
    // Version 3 (`NOTIFYICON_VERSION`), not 4: version 4 moves the click out of
    // `lParam`'s low word, which is where `tray_click` reads it, and suppresses the
    // standard tooltip the icon carries. Version 3 is the minimum the shell accepts
    // a balloon notification on, which is what the minimise button needs.
    icon.Anonymous.uVersion = NOTIFYICON_VERSION;
    copy_wide(&mut icon.szTip, APP_TITLE);
    if Shell_NotifyIconW(op, &icon) != TRUE {
        return false;
    }
    // Documented: `NIM_SETVERSION` has to be sent once every time an icon is added,
    // and the `uVersion` in the `NIM_ADD` above is not enough on its own. A balloon
    // for an icon the shell still treats as version 0 is dropped without a word.
    if op == NIM_ADD {
        Shell_NotifyIconW(NIM_SETVERSION, &icon);
    }
    true
}

/// The balloon the first minimise shows: the window has just vanished and the tray
/// is the only place it can still be found, so the tray says so. Shown once per
/// run - see `App::ballooned`.
unsafe fn tray_balloon(dialog: HWND) {
    let mut icon = NOTIFYICONDATAW {
        cbSize: mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: dialog,
        uID: TRAY_ID,
        // Only the notification's own fields: a modify that names no other flag
        // leaves the icon, its tooltip and its callback message as they are.
        uFlags: NIF_INFO,
        dwInfoFlags: NIIF_INFO,
        ..Default::default()
    };
    copy_wide(&mut icon.szInfoTitle, APP_TITLE);
    copy_wide(&mut icon.szInfo, BALLOON_TEXT);
    if Shell_NotifyIconW(NIM_MODIFY, &icon) != TRUE {
        // Nothing to do about it, and nothing the user should be interrupted with:
        // the app is running, which is the fact the balloon was going to say.
        log("could not show the tray balloon");
    }
}

/// Fill one of the tray descriptor's fixed UTF-16 fields, always leaving a
/// terminator: a field the shell reads as unterminated is a tooltip that runs into
/// whatever follows it in memory. The text is cut rather than the buffer grown,
/// because the length is the shell's own limit.
fn copy_wide<const N: usize>(field: &mut [u16; N], text: &str) {
    let mut len = 0usize;
    for unit in text.encode_utf16().take(N - 1) {
        field[len] = unit;
        len += 1;
    }
    field[len] = 0;
}

/// The right-click menu, returning the command the user chose.
unsafe fn tray_menu(dialog: HWND) -> Option<usize> {
    // Documented requirement: without this the menu stays glued to the screen
    // after a click somewhere else.
    SetForegroundWindow(dialog);
    let menu: HMENU = CreatePopupMenu();
    if menu.is_null() {
        return None;
    }
    for (id, text) in [
        (IDM_SETTINGS, "Settings\u{2026}"),
        (IDM_SWITCH, "Switch now"),
        (IDM_QUIT, "Quit"),
    ] {
        let text = wide(text);
        AppendMenuW(menu, MF_STRING, id, text.as_ptr());
        if id == IDM_SWITCH {
            // A line over Quit: above it the monitor changes, below it only the
            // process does.
            AppendMenuW(menu, MF_SEPARATOR, 0, ptr::null());
        }
    }
    let mut cursor = POINT::default();
    GetCursorPos(&mut cursor);
    let flags: TRACK_POPUP_MENU_FLAGS = TPM_RIGHTBUTTON | TPM_RETURNCMD;
    let chosen = TrackPopupMenu(menu, flags, cursor.x, cursor.y, 0, dialog, ptr::null());
    // Also documented: this nudge is what makes the shell redraw the notification
    // area once the menu has gone away.
    PostMessageW(dialog, WM_NULL, 0, 0);
    DestroyMenu(menu);
    (chosen > 0).then_some(chosen as usize)
}

/// Bring the window up, out of a minimized state if that is where it is, and take
/// the foreground so the capture field can be clicked straight away.
unsafe fn show_settings(dialog: HWND) {
    ShowWindow(
        dialog,
        if IsIconic(dialog) != FALSE {
            SW_RESTORE
        } else {
            SW_SHOW
        },
    );
    SetForegroundWindow(dialog);
}

/// Put the window away: the caption's minimise button, or Esc. The hotkey is
/// re-registered on the way out rather than left to whatever `SW_HIDE` does to the
/// focus: if the capture field still had it, the combo is unregistered, and a tray
/// app whose hotkey died because somebody pressed a key is the exact failure this
/// design is not allowed to have. `resume` is a no-op when the combo is already
/// live.
///
/// `explain` is the minimise case: the window has just gone with no other trace of
/// the app left on screen, so the first one of those says so from the tray. The
/// error this brings back is the caller's to show, once `App` is not borrowed.
unsafe fn hide(app: &mut App, dialog: HWND, explain: bool) -> Option<String> {
    let problem = app.hotkeys.resume().err().map(|e| e.to_string());
    ShowWindow(dialog, SW_HIDE);
    if explain && !app.ballooned {
        app.ballooned = true;
        tray_balloon(dialog);
    }
    problem
}

/// "Switch now": the menu's job is to start it, the worker's to write the
/// monitor. `delay_ms` is deliberately not waited here - that grace period exists
/// for the hotkey, whose keys are still down when it fires.
unsafe fn switch_now(app: &mut App, dialog: HWND) -> Option<String> {
    let cfg = app.saved_cfg.clone();
    // The same refusal Save and the CLI apply: 0 is the template's "unset", and on
    // some panels writing 0 to Input Select means no source at all.
    if cfg.target_input == 0 {
        return Some("target_input is 0: pick the input the other machine uses".to_string());
    }
    // Nothing is said while the write is on its way: there is no line to say it in,
    // the panel answers in a fraction of a second or the job brings back the
    // failure, and the window can be closed the whole time it runs.
    spawn_job(app, dialog, move || {
        JobResult::Applied(ddc::apply(&cfg).map_err(|e| format!("{e:#}")))
    });
    None
}

/// The whole desk, off the UI thread, in one sweep: the combo's items, the chosen
/// panel's current input and input list, and the panel position the hotkey keeps.
///
/// This is the single job that replaced two. The listing and the input read each
/// enumerated the desk and read every panel's capability string for themselves, so
/// the window waited through both sweeps, one behind the other on the hardware
/// lock; the hotkey then read the desk a third time when its first press found its
/// cache empty. One sweep, and its `Resolved` handed to
/// [`hotkey::HotkeyController::seed`], is what makes the window and the first press
/// cost nothing on top of the read that has to happen anyway.
///
/// Both controls carry the wait, because both are answered by this one job. A
/// sweep already running is not started again: it is the same question, already
/// asked, and its answer fills these controls whenever it lands.
unsafe fn read_desk(app: &mut App, dialog: HWND) {
    if app.desk_reading {
        return;
    }
    app.desk_reading = true;
    mark_monitors(dialog, READING);
    mark_targets(dialog, READING_INPUTS);
    let pattern = app.cfg.monitor.clone();
    spawn_job(app, dialog, move || {
        JobResult::Desk(ddc::read_desk(pattern.as_deref()).map_err(|e| format!("{e:#}")))
    });
}

/// The selected monitor's current input and declared input list. The status names
/// the inputs because that read goes through the retried capability read.
///
/// The two refreshes that are about one panel's list rather than about what is
/// plugged in - another monitor picked in the combo, and the Reset that names a
/// different panel - call this instead of `read_desk`: the combo's items are
/// already the answer to "what is here", so there is nothing to list again.
unsafe fn read_targets(app: &mut App, dialog: HWND) {
    mark_targets(dialog, READING_INPUTS);
    // The stored sweep describes the panel the combo named before this choice, so
    // it is no longer the answer to "what is the desk like": the next fill that
    // wants both controls reads the desk again rather than showing this panel's
    // list beside the other panel's readings.
    app.desk = None;
    let pattern = app.cfg.monitor.clone();
    spawn_job(app, dialog, move || {
        JobResult::Targets(ddc::read_targets(pattern.as_deref()).map_err(|e| format!("{e:#}")))
    });
}

/// Give a combo the one item this app owns, and nothing else: the state of a read
/// rather than the answer to it. `fill_monitors` and `fill_targets` put the real
/// items back when the answer comes.
unsafe fn set_single_item(dialog: HWND, id: c_int, text: &str) {
    SendDlgItemMessageW(dialog, id, CB_RESETCONTENT, 0, 0);
    let item = wide(text);
    SendDlgItemMessageW(dialog, id, CB_ADDSTRING, 0, item.as_ptr() as LPARAM);
}

/// The monitor combo, reduced to `reading…` or `could not read`. Selecting the
/// item is what shows the word in the closed combo; `CB_SETCURSEL` sends no
/// notification, so it cannot be mistaken for a chosen monitor.
unsafe fn mark_monitors(dialog: HWND, text: &str) {
    set_single_item(dialog, IDC_MONITOR, text);
    SendDlgItemMessageW(dialog, IDC_MONITOR, CB_SETCURSEL, 0, 0);
}

/// The target combo's list, likewise. Its editable half is put back exactly as it
/// was: the read is about what the panel offers, not about what the user is
/// configured to switch to, and `CB_RESETCONTENT` clears the field's text along
/// with the items. A read that took the number away would look like a lost setting.
unsafe fn mark_targets(dialog: HWND, text: &str) {
    let keep = control_text(dialog, IDC_TARGET);
    set_single_item(dialog, IDC_TARGET, text);
    // The item is deliberately left unselected: selecting it would put the status
    // text in the field, which is the opposite of what this control has to keep
    // saying.
    let keep = wide(&keep);
    SetDlgItemTextW(dialog, IDC_TARGET, keep.as_ptr());
}

/// Run `work` on its own thread and post [`WM_JOBS`] when it is done.
///
/// A thread per request rather than a queue worker: a sweep and a target read
/// legitimately overlap when another monitor is picked mid-refresh, and a panel
/// that has stopped answering must not be able to stall the other one. The result
/// is queued before the post, so the UI thread can never see a message whose
/// payload is not there yet.
fn spawn_job(app: &App, dialog: HWND, work: impl FnOnce() -> JobResult + Send + 'static) {
    let jobs = Arc::clone(&app.jobs);
    // `HWND` is a raw pointer, which Rust will not send across threads. The
    // number is the same pointer and is used only to post: if the window is gone
    // by then, `PostMessageW` fails and the result is dropped with the worker.
    let target = dialog as usize;
    std::thread::spawn(move || {
        let result = work();
        jobs.lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(result);
        unsafe {
            PostMessageW(target as HWND, WM_JOBS, 0, 0);
        }
    });
}

/// The capture field's subclass: it takes every key, including the ones the dialog
/// manager would otherwise spend on Tab and on the default button.
unsafe extern "system" fn hotkey_subclass(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _subclass: usize,
    state: usize,
) -> LRESULT {
    match msg {
        WM_GETDLGCODE => DLGC_WANTALLKEYS as LRESULT,
        WM_SETFOCUS => {
            // Being focused *is* the capture state, and the caret in a read-only
            // field says so: with no status line there is nothing else to say it
            // in, and the caption under the field has told the user what a click
            // means since before this did.
            let app = &mut *(state as *mut App);
            // The registration goes first: pressing the new keys while the old
            // combo is live would switch the monitor mid-capture and move the
            // keyboard to the other machine before the field saw a single key.
            app.hotkeys.suspend();
            DefSubclassProc(hwnd, msg, wparam, lparam)
        }
        WM_KILLFOCUS => {
            // Reaching the end of a capture is any way out of the field: another
            // control, Save, or closing the window. The borrow is scoped so any
            // box it leads to comes after it: `MessageBoxW` pumps messages, and
            // the box taking the focus re-enters this same field.
            let problem = {
                let app = &mut *(state as *mut App);
                app.hotkeys.resume().err().map(|e| e.to_string())
            };
            report(GetParent(hwnd), problem);
            DefSubclassProc(hwnd, msg, wparam, lparam)
        }
        WM_KEYDOWN | WM_SYSKEYDOWN => {
            let vk = wparam as u32;
            // A bare Tab is the way out of the field: `WM_GETDLGCODE` asked for it,
            // so the dialog manager will not move the focus for us, and a capture
            // box you can only leave with a mouse is a trap. Tab with a modifier
            // still records, because that is a usable combo.
            if vk == VK_TAB as u32 && !any_modifier() {
                SendMessageW(GetParent(hwnd), WM_NEXTDLGCTL, 0, 0);
                return 0;
            }
            // Same scoping as above: a refusal is the only thing this arm says out
            // loud, and it is said once the state is not borrowed.
            let problem = {
                let app = &mut *(state as *mut App);
                if vk == VK_ESCAPE as u32 {
                    app.capture = None;
                    app.fill_hotkey(GetParent(hwnd));
                    None
                } else if let Some(combo) = combo_from_key(vk) {
                    if !any_modifier() {
                        // A global hotkey with no modifier steals that key from
                        // every window on the desktop, including the one being
                        // typed in.
                        Some("add Ctrl, Alt, Shift or Win to it".to_string())
                    } else {
                        // The config's own syntax goes into `capture` and the short
                        // form into the field: what is shown is not what gets
                        // saved, and Save is what puts it on the wire.
                        app.capture = Some(combo);
                        app.fill_hotkey(GetParent(hwnd));
                        None
                    }
                } else if !is_modifier(vk) {
                    // Silence here would look like a dead field: a modifier on its
                    // own is still on the way to a combo, but the numpad, the media
                    // keys and the IME keys never will be.
                    Some(
                        "that key has no name in a combo: use a letter, a digit, F1-F24 or an arrow"
                            .to_string(),
                    )
                } else {
                    None
                }
            };
            report(GetParent(hwnd), problem);
            // Swallowed either way, so a bare modifier cannot put a character in
            // the field and Enter cannot press Save by mistake.
            0
        }
        // Everything else, including the teardown messages. This arm never touches
        // `state`, which is what makes it safe in the window's last moments: the
        // field is destroyed after the dialog's `WM_DESTROY` but before its
        // `WM_NCDESTROY` frees the state.
        _ => DefSubclassProc(hwnd, msg, wparam, lparam),
    }
}

/// The combo typed just now: modifiers from the keyboard state, the main key from
/// the virtual-key code. `None` for a bare modifier press, which is a key on the
/// way to a combo rather than one, and for any key with no name in the config's
/// syntax.
fn combo_from_key(vk: u32) -> Option<KeyCombo> {
    Some(KeyCombo {
        ctrl: key_down(VK_CONTROL as c_int),
        alt: key_down(VK_MENU as c_int),
        shift: key_down(VK_SHIFT as c_int),
        // Either Windows key is the same modifier: `global-hotkey` registers one
        // id and the shell reports whichever of the two went down.
        meta: key_down(VK_LWIN as c_int) || key_down(VK_RWIN as c_int),
        key: key_name(vk)?,
    })
}

/// Held rather than released: the high bit is the down state, the low bit is the
/// toggle, which is not what a modifier check wants.
fn key_down(vk: c_int) -> bool {
    unsafe { GetKeyState(vk) < 0 }
}

/// Ctrl, Alt, Shift and Win, either side of the keyboard: one of these is a key on
/// the way to a combo rather than one that can never be part of it, which is the
/// difference between waiting quietly and reporting a dead field.
fn is_modifier(vk: u32) -> bool {
    // 0xA0..=0xA5 are the six left/right codes; the three plain ones are what
    // `GetKeyState` takes and what some drivers report instead.
    (VK_LSHIFT as u32..=VK_RMENU as u32).contains(&vk)
        || matches!(
            vk,
            x if x == VK_CONTROL as u32
                || x == VK_MENU as u32
                || x == VK_SHIFT as u32
                || x == VK_LWIN as u32
                || x == VK_RWIN as u32
        )
}

/// Is any modifier held right now? A combo without one is a key taken from every
/// window on the desktop, and Tab alone has to stay a navigation key.
fn any_modifier() -> bool {
    key_down(VK_CONTROL as c_int)
        || key_down(VK_MENU as c_int)
        || key_down(VK_SHIFT as c_int)
        || key_down(VK_LWIN as c_int)
        || key_down(VK_RWIN as c_int)
}

/// A virtual-key code as the W3C `code` the config and `global-hotkey` speak, or
/// `None` when the key cannot be the main key of a combo.
fn key_name(vk: u32) -> Option<String> {
    // Letters and digits: the virtual-key code is the ASCII value, so the W3C
    // name is that value with its class prefix in front of it.
    if (VK_A..VK_A + 26).contains(&vk) {
        return Some(format!("Key{}", char::from_u32(vk)?));
    }
    if (VK_0..VK_0 + 10).contains(&vk) {
        return Some(format!("Digit{}", char::from_u32(vk)?));
    }
    // F1..F24 are consecutive from 0x70.
    if (VK_F1 as u32..=VK_F24 as u32).contains(&vk) {
        return Some(format!("F{}", vk - VK_F1 as u32 + 1));
    }
    let name = match vk {
        // The OEM keys are named by position on a US layout, and so are the W3C
        // codes, so recording the key under the glyph the user sees is the same
        // answer on any keyboard - the combo is matched by position, as Windows
        // itself matches `RegisterHotKey` ids.
        x if x == VK_OEM_3 as u32 => "Backquote",
        x if x == VK_OEM_MINUS as u32 => "Minus",
        x if x == VK_OEM_PLUS as u32 => "Equal",
        x if x == VK_OEM_4 as u32 => "BracketLeft",
        x if x == VK_OEM_5 as u32 => "Backslash",
        x if x == VK_OEM_6 as u32 => "BracketRight",
        x if x == VK_OEM_7 as u32 => "Quote",
        x if x == VK_OEM_1 as u32 => "Semicolon",
        x if x == VK_OEM_2 as u32 => "Slash",
        x if x == VK_OEM_COMMA as u32 => "Comma",
        x if x == VK_OEM_PERIOD as u32 => "Period",
        x if x == VK_SPACE as u32 => "Space",
        x if x == VK_RETURN as u32 => "Enter",
        x if x == VK_TAB as u32 => "Tab",
        x if x == VK_ESCAPE as u32 => "Escape",
        x if x == VK_BACK as u32 => "Backspace",
        x if x == VK_UP as u32 => "ArrowUp",
        x if x == VK_DOWN as u32 => "ArrowDown",
        x if x == VK_LEFT as u32 => "ArrowLeft",
        x if x == VK_RIGHT as u32 => "ArrowRight",
        x if x == VK_HOME as u32 => "Home",
        x if x == VK_END as u32 => "End",
        x if x == VK_PRIOR as u32 => "PageUp",
        x if x == VK_NEXT as u32 => "PageDown",
        x if x == VK_INSERT as u32 => "Insert",
        x if x == VK_DELETE as u32 => "Delete",
        // Modifiers (left and right Ctrl, Alt, Shift, Win) and the keys with no
        // usable name - IME dead keys, the numpad, media and browser keys - all
        // land here, and none of them can be the key of a combo worth showing.
        _ => return None,
    };
    Some(name.to_string())
}

/// `VK_A`..`VK_Z` and `VK_0`..`VK_9` are the ASCII values of the letters and the
/// digits. The ranges are written as plain numbers so the arithmetic beside them
/// reads as ASCII rather than as a keyboard layout.
const VK_A: u32 = 0x41;
const VK_0: u32 = 0x30;

/// A hotkey spec as the user reads it, falling back to the raw text when the file
/// holds something this parser refuses: the field has to show what is really
/// saved, not a cleaned-up lie.
fn combo_text(spec: &str) -> String {
    KeyCombo::parse(spec)
        .map(|combo| combo.display())
        .unwrap_or_else(|_| spec.to_string())
}

/// Does a config `monitor` pattern select this enumerated display? The same test
/// `ddc::find_monitor` uses: the pattern it generated itself, or a
/// case-insensitive substring of what the panel calls itself. An entry with no
/// pattern (two panels Windows cannot name apart, or the auto entry) is matched
/// only by the pattern of a saved config that says the same thing about it.
fn matches_pattern(pattern: &str, entry: &ddc::DisplayEntry) -> bool {
    entry.pattern.as_deref() == Some(pattern)
        || entry.label.to_lowercase().contains(&pattern.to_lowercase())
}

/// The dialog's state as a borrow, or `None` once it has been freed. Every path
/// that can be reached after a nested message loop (a modal prompt, the tray
/// menu) goes through this, because a Quit handled inside that loop has already
/// torn the dialog down.
unsafe fn app_mut(dialog: HWND) -> Option<&'static mut App> {
    let raw = app_of(dialog);
    (!raw.is_null()).then(|| &mut *raw)
}

/// The dialog's state as a raw pointer, or null before `WM_INITDIALOG` stored it
/// and after `WM_NCDESTROY` dropped it.
unsafe fn app_of(dialog: HWND) -> *mut App {
    GetWindowLongPtrW(dialog, DWLP_USER) as *mut App
}

/// Put up whatever a handler brought back, unless it brought back nothing. Every
/// handler in this file ends this way: the message is worked out while `App` is
/// borrowed and said after it is not, because `MessageBoxW` pumps messages and a
/// second look at this window inside that loop would borrow the state again.
fn report(dialog: HWND, problem: Option<String>) {
    if let Some(text) = problem {
        error_dialog(dialog, &text);
    }
}

/// Say something the user has to act on, in a dialog titled with the app, because
/// the window has no room left to say it in: there is no status text anywhere, and
/// a failed save, a refused hotkey and a failed reset are all the user would
/// otherwise never learn happened. The same words go to the log, so they are still
/// there after the box has been dismissed - which is the whole reason a modal
/// replaces what used to be a line of static.
fn error_dialog(dialog: HWND, text: &str) {
    log(text);
    let message = wide(text);
    let title = wide(APP_TITLE);
    unsafe {
        MessageBoxW(
            dialog,
            message.as_ptr(),
            title.as_ptr(),
            MB_ICONERROR | MB_OK,
        );
    }
}

/// The text of an edit, or of a combo's edit half. 256 units is far past what
/// an input number, typed decimal or hex, can hold.
unsafe fn control_text(dialog: HWND, id: c_int) -> String {
    let mut buf = [0u16; 256];
    let len = GetDlgItemTextW(dialog, id, buf.as_mut_ptr() as PWSTR, buf.len() as i32) as usize;
    String::from_utf16_lossy(&buf[..len.min(buf.len())])
}

/// UTF-16 with the terminator every `...W` call wants. The `Vec` owns the buffer
/// for exactly as long as the pointer is in flight. Shared with `install.rs`,
/// which is the other module in this binary that talks to Win32.
pub(crate) fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// `MAKEINTRESOURCEW`: in a name-typed argument, a resource id is a pointer whose
/// high word is zero, which is what windows-sys wants where C has the macro.
fn makeintresource(id: u16) -> PCWSTR {
    id as usize as PCWSTR
}

/// A start that cannot go on, said where a window-subsystem binary is heard: with
/// no console attached its stderr reaches nobody, and the user would be left
/// staring at the absence of a tray icon.
unsafe fn startup_error(text: &str) -> Result<()> {
    let message = wide(text);
    let title = wide(APP_TITLE);
    MessageBoxW(
        ptr::null_mut(),
        message.as_ptr(),
        title.as_ptr(),
        MB_ICONERROR,
    );
    log(&format!("startup failed: {text}"));
    Err(anyhow!(text.to_string()))
}
