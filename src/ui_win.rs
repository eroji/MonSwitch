//! The Windows settings dialog, the tray icon and the message pump that drives
//! both.
//!
//! One thread owns everything the user can touch: the dialog is modeless
//! (`CreateDialogParamW`) and the tray icon's clicks are posted to that same
//! window, so a single `GetMessage` loop serves both. That is also what lets
//! `WM_CLOSE` mean "hide" - the hotkey and the tray item outlive the window, and
//! only the tray menu's Quit ends the process.
//!
//! DDC/CI is why there are job threads: a capability-string read costs hundreds
//! of milliseconds per monitor and a VCP write can block for a second on a panel
//! that has stopped answering, so no `ddc::` call ever runs on the UI thread. A
//! worker drops its result in a shared queue and posts `WM_APP + 2`; the dialog
//! procedure is the only reader of that queue, which is what keeps `App` itself
//! free of locks and of `Send` bounds.

// Edition 2024 asks for an `unsafe { }` around every unsafe call. This module is
// Win32 from end to end: the calls take window handles that outlive the frame and
// pointers into buffers the same frame owns, which is what each function here
// already states as its precondition. Repeating the block sixty times would
// restate the same claim sixty times, so it is made once instead.
#![allow(unsafe_op_in_unsafe_fn)]

use crate::{ddc, hotkey, log, parse_num};
use anyhow::{Result, anyhow};
use monswitch::config::{self, Config, LoadStatus};
use monswitch::keycombo::KeyCombo;
use monswitch::vesa;
use std::ffi::c_void;
use std::mem;
use std::os::raw::c_int;
use std::ptr;
use std::sync::{Arc, Mutex};
use windows_sys::Win32::Foundation::{
    ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_PATH_NOT_FOUND,
    ERROR_SUCCESS, FALSE, GetLastError, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, TRUE,
    WIN32_ERROR, WPARAM,
};
use windows_sys::Win32::System::LibraryLoader::{GetModuleFileNameW, GetModuleHandleW};
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE, KEY_WOW64_64KEY, REG_OPTION_NON_VOLATILE, REG_SZ,
    RRF_RT_REG_SZ, RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegGetValueW, RegOpenKeyExW,
    RegSetValueExW,
};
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
    DefSubclassProc, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFY_ICON_MESSAGE,
    NOTIFYICONDATAW, SetWindowSubclass, Shell_NotifyIconW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, BM_GETCHECK, BM_SETCHECK, CB_ADDSTRING, CB_GETCURSEL, CB_RESETCONTENT,
    CB_SETCURSEL, CBN_SELCHANGE, CreateDialogParamW, CreatePopupMenu, DLGC_WANTALLKEYS,
    DestroyMenu, DestroyWindow, DispatchMessageW, FindWindowW, GetCursorPos, GetDlgItem,
    GetDlgItemTextW, GetMessageW, GetParent, GetWindowLongPtrW, HMENU, IDCANCEL, IDYES,
    IsDialogMessageW, IsIconic, LoadIconW, MB_ICONERROR, MB_ICONQUESTION, MB_YESNO, MF_SEPARATOR,
    MF_STRING, MSG, MessageBoxW, PostMessageW, PostQuitMessage, SC_MINIMIZE, SW_HIDE, SW_RESTORE,
    SW_SHOW, SWP_NOACTIVATE, SWP_NOZORDER, SendDlgItemMessageW, SendMessageW, SetDlgItemTextW,
    SetForegroundWindow, SetWindowLongPtrW, SetWindowPos, ShowWindow, TPM_RETURNCMD,
    TPM_RIGHTBUTTON, TRACK_POPUP_MENU_FLAGS, TrackPopupMenu, TranslateMessage,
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
const IDC_CLOSE: c_int = 1009;
const IDC_STATUS: c_int = 1010;
const IDC_AUTOSTART: c_int = 1011;

/// The login-time autostart location: the key the Run dialog, Task Manager's
/// Startup tab and every other launcher write, under `HKCU` so no elevation is
/// needed and the entry belongs to whoever is logged in.
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
/// The value name within it. One per program, so this is monswitch's slot; a
/// second copy of the app writing a different path would land here too, which is
/// why the checkbox compares the whole command rather than just its presence.
const RUN_VALUE: &str = "monswitch";
/// What the Run-key handles are opened for: `KEY_SET_VALUE`, to write or delete the
/// value, and `KEY_WOW64_64KEY` because this is a 64-bit binary and the Run key has
/// one view per word size. Without the flag a 32-bit build would write the WOW64
/// view and the entry would be invisible to Task Manager, Settings and `regedit`,
/// which all read the 64-bit one; on 32-bit Windows, where there is only one view,
/// the flag is ignored. It is what every other writer of that key passes.
const RUN_ACCESS: u32 = KEY_SET_VALUE | KEY_WOW64_64KEY;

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

/// What the status line says while each background read is in flight. Only the
/// oldest one still running is named: the window starts both at once and either
/// can answer first, so the line says "reading the monitor's inputs" from the
/// moment the monitor list arrives until the panel does.
const READING_MONITORS: &str = "reading monitors\u{2026}";
const READING_TARGETS: &str = "reading the monitor\u{2019}s inputs\u{2026}";

/// Window title, caption and tray tooltip. The second instance finds the running
/// one by this text, so it is a contract with `FindWindowW` as much as a label.
const APP_TITLE: &str = "monswitch";

/// Single-instance lock name. `Local\` is per-session on purpose: two users on
/// one machine each own a keyboard, so each gets to own a monswitch.
const INSTANCE_MUTEX: &str = "Local\\monswitch";

/// What a finished job brought back. The `String` errors are formatted with
/// `{:#}` by the worker, because the UI thread must be able to show a DDC failure
/// without knowing anything about the layer that produced it.
enum JobResult {
    /// The current input and the declared input list of one monitor.
    Targets(Result<ddc::Targets, String>),
    /// Every DDC/CI-capable monitor, for the monitor combo.
    DisplayList(Result<Vec<ddc::DisplayEntry>, String>),
    /// "Switch now" wrote, or failed to write, the configured input. The `Ok`
    /// value is the panel the write landed on, in the same words `list` prints.
    Applied(Result<String, String>),
}

/// A background read the dialog can have in flight, and the line the status
/// shows while it is the oldest one outstanding.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Read {
    /// `ddc::list_displays`: the monitor combo's items.
    Monitors,
    /// `ddc::read_targets`: the current input and the list the panel declares.
    Targets,
}

impl Read {
    /// What the status line says while this read is being waited for.
    fn text(self) -> &'static str {
        match self {
            Read::Monitors => READING_MONITORS,
            Read::Targets => READING_TARGETS,
        }
    }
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
    /// Last status line, so a control refresh can put it back.
    status: String,
    /// The reads whose results have not arrived yet, oldest first. The dialog
    /// opens two at once and either can answer first, so "is anything still
    /// being read?" has to be answered from this list and not from what the
    /// status line says: the first answer must not blank the line the second
    /// read is still entitled to, and re-showing the dialog can put a second
    /// pair in flight before the first has been collected.
    reads: Vec<Read>,
    /// The status line is one of the reading texts, which is the only case in
    /// which a read may overwrite or clear it. Every other line - the config
    /// error that opened the window, a save that failed, a switch that worked -
    /// is a message the user has not read yet, and `say` takes the line back
    /// from the reads when it puts one up.
    reading: bool,
    /// The monitor combo's items, index for index.
    displays: Vec<ddc::DisplayEntry>,
    /// The last read of the monitor the combo names.
    targets: ddc::Targets,
    /// A combo the user captured and has not saved yet.
    capture: Option<KeyCombo>,
    /// Results waiting for the UI thread. A queue rather than a one-slot cell
    /// because the dialog opens two reads at once, and one slot would let the
    /// second overwrite the first before anyone looked at either.
    jobs: Arc<Mutex<Vec<JobResult>>>,
}

impl App {
    /// Put `text` in the status line and keep it as the dialog's state.
    unsafe fn say(&mut self, dialog: HWND, text: impl Into<String>) {
        self.status = text.into();
        // Nothing a read is waiting for can explain this line away: from now on
        // only the user can change it. `show_reading` claims it back for a read
        // that is still in flight, after its own call to this.
        self.reading = false;
        let shown = wide(&self.status);
        SetDlgItemTextW(dialog, IDC_STATUS, shown.as_ptr());
    }

    /// A save or reset that failed: the same words in the status static and in
    /// the log. A status line the user clicks past leaves nothing behind, and a
    /// refused write is precisely the message someone has to diagnose afterwards
    /// from the file alone.
    unsafe fn fail(&mut self, dialog: HWND, text: impl Into<String>) {
        let text = text.into();
        log(&text);
        self.say(dialog, text);
    }

    /// A read is on its way: take the line for it, unless the line is holding a
    /// message the user has not read yet. The oldest read in flight is the one
    /// named, so the second read starting leaves the first one's line standing.
    unsafe fn read_started(&mut self, dialog: HWND, read: Read) {
        self.reads.push(read);
        self.show_reading(dialog);
    }

    /// A read has answered, with the list or with a failure: either way the
    /// window is not waiting for it any more, and the line moves to the read
    /// still in flight or back to empty when none is.
    unsafe fn read_done(&mut self, dialog: HWND, read: Read) {
        // Remove one, not all: re-showing the dialog can put a second list read
        // in flight while the first is still running, and each answer pays for
        // exactly one of them.
        if let Some(at) = self.reads.iter().position(|running| *running == read) {
            self.reads.remove(at);
        }
        self.show_reading(dialog);
    }

    /// Draw the status line the reads are owed: the oldest one still in flight,
    /// or nothing at once the last has answered. Only a line that is empty or
    /// already a read's is drawn over - a config error, a failed save or a
    /// finished switch is a message the user has not read, and `say` has already
    /// taken the line out of the reads' hands by setting `reading` to false.
    unsafe fn show_reading(&mut self, dialog: HWND) {
        let text = match self.reads.first() {
            Some(read) => read.text(),
            None => "",
        };
        if self.reading || self.status.is_empty() {
            self.say(dialog, text);
            self.reading = !text.is_empty();
        }
    }

    /// `WM_INITDIALOG`: take the capture field's keys, show what the config says,
    /// then read the monitors. Both reads are jobs, so the dialog paints before
    /// the first one answers.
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
        read_monitors(dialog, self);
        read_targets(dialog, self);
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

/// The dialog, the tray icon and the pump. Returns when the user quits from the
/// tray menu, or straight away if another monswitch is already running.
pub fn run() -> Result<()> {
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
        // one startup failure that cannot be reported in a status line, because
        // there would be nothing left to show it in.
        let mut hotkeys = match hotkey::HotkeyController::new() {
            Ok(controller) => controller,
            Err(e) => {
                return startup_error(&format!("could not take over the hotkey keys: {e:#}"));
            }
        };
        let (cfg, mut status, mut show) = match config::load_status() {
            LoadStatus::Ok(cfg) => (cfg, String::new(), false),
            // Neither of these has a usable combo, so the hotkey is left
            // unregistered rather than failing startup: the window is the fix.
            LoadStatus::Missing(path) => (
                Config::default(),
                format!(
                    "no config at {} yet - pick an input and press Save",
                    path.display()
                ),
                true,
            ),
            // The serde message already names the key that broke.
            LoadStatus::Invalid(path, msg) => (
                Config::default(),
                format!("{}: {msg}", path.display()),
                true,
            ),
        };
        // The template ships `target_input = 0x00`, which the CLI refuses to
        // switch with. Grabbing a global hotkey for a config that cannot do
        // anything is worse than showing the window and saying why.
        if status.is_empty() && cfg.target_input == 0 {
            status = "target_input is 0: pick the input the other machine uses".to_string();
            show = true;
        }
        // Registering is for a config that parsed and has a target; anything else
        // has nothing for the key to do.
        if status.is_empty()
            && let Err(e) = hotkeys.apply(&cfg.hotkey)
        {
            status = e.to_string();
            show = true;
        }
        // Unconditional, and after the registration so the line says what the app
        // actually came up as: an empty status is a healthy start, anything else is
        // the reason the key does nothing, and `apply` has already logged the combo
        // it took or the one it refused. Without this a start that went wrong in a
        // way the window never showed leaves no trace at all.
        log(&format!("starting: {status}"));
        let saved_cfg = cfg.clone();

        let app = Box::into_raw(Box::new(App {
            hotkeys,
            cfg,
            saved_cfg,
            status,
            reads: Vec::new(),
            reading: false,
            displays: Vec::new(),
            targets: ddc::Targets::default(),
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

        // Hidden unless the config needs the user or the hotkey would not take.
        if show {
            show_settings(dialog);
        }
        pump_messages(dialog);
        Ok(())
    }
}

/// True when another monswitch already holds [`INSTANCE_MUTEX`], after asking it
/// to show its window. The handle is deliberately never closed: letting go of it
/// while this process runs would allow a third copy beside it, and process exit
/// closes it for us.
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
            if let Some(app) = app_mut(dialog) {
                job_done(dialog, app);
            }
            TRUE as LRESULT
        }
        WM_SHOW_SETTINGS => {
            show_settings(dialog);
            // Reading again on show is the difference between a dialog that
            // reflects the desk and one that remembers it: the usual reason to
            // open it is that something was just plugged in or switched. The login
            // entry is deliberately not re-read here: it is read once at
            // `WM_INITDIALOG`, and an unticked-but-unsaved box then survives a
            // hide/show like an unsaved edit does.
            if let Some(app) = app_mut(dialog) {
                read_monitors(dialog, app);
                read_targets(dialog, app);
            }
            TRUE as LRESULT
        }
        WM_SWITCH_NOW => {
            if let Some(app) = app_mut(dialog) {
                switch_now(dialog, app);
            }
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
        // closed most of the time is the clutter the user asked us not to have.
        // Only `SC_MINIMIZE` is taken - the mask drops the low four bits, which
        // carry the click's coordinates for some system commands - and everything
        // else, `SC_CLOSE` included, still goes to the dialog manager's default
        // handling.
        WM_SYSCOMMAND if (wparam as u32) & 0xFFF0 == SC_MINIMIZE => {
            hide(dialog);
            TRUE as LRESULT
        }
        // Hiding, not closing: the hotkey has to keep working, which is the whole
        // reason this app has a tray icon.
        WM_CLOSE => {
            hide(dialog);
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

    if id == IDC_RESET {
        // The prompt runs its own message loop, so it happens before `App` is
        // borrowed at all: a Quit handled inside that loop frees the state, and
        // `app_mut` afterwards is what notices.
        let text =
            wide("Reset monswitch to its default settings? Your current config is replaced.");
        let title = wide(APP_TITLE);
        if MessageBoxW(
            dialog,
            text.as_ptr(),
            title.as_ptr(),
            MB_YESNO | MB_ICONQUESTION,
        ) == IDYES
            && let Some(app) = app_mut(dialog)
        {
            reset(dialog, app);
        }
        return TRUE as LRESULT;
    }

    let Some(app) = app_mut(dialog) else {
        return FALSE as LRESULT;
    };
    // The borrow above is safe across everything below: no call in these arms
    // pumps messages, so nothing can re-enter this window while it is held.
    match (id, code) {
        (IDC_SAVE, _) => {
            save(dialog, app);
            TRUE as LRESULT
        }
        // Close and Esc mean the same thing here, and Esc must not trigger Save.
        (IDC_CLOSE, _) | (IDCANCEL, _) => {
            hide(dialog);
            TRUE as LRESULT
        }
        // Another monitor is another input list, so it gets read again.
        (IDC_MONITOR, CBN_SELCHANGE) => {
            let idx = SendDlgItemMessageW(dialog, IDC_MONITOR, CB_GETCURSEL, 0, 0);
            if let Some(entry) = (idx >= 0).then(|| app.displays.get(idx as usize)).flatten() {
                // `None` is a real choice: the panels here cannot be told apart
                // by name, so the config saves nothing and `find_monitor` probes.
                app.cfg.monitor = entry.pattern.clone();
            }
            read_targets(dialog, app);
            TRUE as LRESULT
        }
        _ => FALSE as LRESULT,
    }
}

/// Write the controls to the config file, then put the captured combo on the
/// wire - or put both back. The file and the live registration must never
/// disagree: the worker that handles a press re-reads the file, so a config saved
/// with a hotkey that was refused would switch to a target the user never agreed
/// to.
unsafe fn save(dialog: HWND, app: &mut App) {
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
            app.fail(dialog, "0 means unset: pick the input to switch to");
            return;
        }
        Some(value) => value,
        None => {
            app.fail(dialog, format!("target input: {}", vesa::TYPED_HINT));
            return;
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
        app.fail(dialog, format!("could not write {}: {e}", path.display()));
        return;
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
            match set_autostart(autostart_checked(dialog)) {
                Ok(()) => app.say(
                    dialog,
                    format!("{shown} switches to {}", vesa::describe(target)),
                ),
                Err(e) => {
                    log(&format!("autostart failed: {e:#}"));
                    app.say(dialog, format!("saved, but autostart did not: {e:#}"));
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
                app.fail(
                    dialog,
                    format!(
                        "{e}; and {} could not be put back: {rollback}",
                        path.display()
                    ),
                );
            } else {
                app.fail(dialog, format!("not saved: {e}"));
            }
        }
    }
}

/// Rewrite the shipped template and read it back: the way out of a
/// hand-corrupted file without leaving the app.
unsafe fn reset(dialog: HWND, app: &mut App) {
    let path = config::config_path();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Err(e) = std::fs::write(&path, config::template()) {
        app.fail(dialog, format!("could not write {}: {e}", path.display()));
        return;
    }
    let fresh = match config::load_status() {
        LoadStatus::Ok(cfg) => cfg,
        // The template went through a moment ago, so this is a filesystem or a
        // permissions problem, and the path is the useful part of the message.
        LoadStatus::Missing(at) => {
            app.fail(
                dialog,
                format!("{} vanished as it was written", at.display()),
            );
            return;
        }
        LoadStatus::Invalid(at, msg) => {
            app.fail(dialog, format!("{}: {msg}", at.display()));
            return;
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
    // the status line says the key is not live yet.
    if let Err(e) = app.hotkeys.apply(&fresh.hotkey) {
        app.fail(dialog, format!("reset, but the hotkey is not live: {e}"));
        return;
    }
    let shown = combo_text(&fresh.hotkey);
    app.say(dialog, format!("reset to defaults; {shown} is live"));
    log("reset the config to the template");
    // The template names a monitor, so the input list has to be read again.
    read_targets(dialog, app);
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
    match run_command() {
        Ok(command) => command.as_deref() == Some(run_command_for(&path).as_str()),
        Err(e) => {
            log(&format!("could not read the Run key: {e:#}"));
            false
        }
    }
}

/// Add or remove monswitch's entry in [`RUN_KEY`], in whichever direction the box
/// says. Only Save calls it: everything else in this window writes on Save, so a
/// tick the user takes back before pressing the button never reaches the registry.
fn set_autostart(enable: bool) -> Result<()> {
    let sub_key = wide(RUN_KEY);
    let value_name = wide(RUN_VALUE);

    if enable {
        let path = exe_path()?;
        let command = wide(&run_command_for(&path));
        // `RegCreateKeyExW` rather than an open: a profile that has never run a
        // launcher has no `Run` key at all, and this is the moment it needs one.
        let mut key: HKEY = ptr::null_mut();
        let status = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                sub_key.as_ptr(),
                0,
                ptr::null(),
                REG_OPTION_NON_VOLATILE,
                RUN_ACCESS,
                ptr::null(),
                &mut key,
                ptr::null_mut(),
            )
        };
        if status != ERROR_SUCCESS {
            return Err(anyhow!("could not open HKCU\\{RUN_KEY}: {}", win32(status)));
        }
        // `REG_SZ`, in UTF-16 including the terminator, because that is what
        // userinit runs at login: an `EXPAND_SZ` would be identical here (no `%`
        // in a path we did not write) and would not be offered by `RRF_RT_REG_SZ`.
        let status = unsafe {
            RegSetValueExW(
                key,
                value_name.as_ptr(),
                0,
                REG_SZ,
                command.as_ptr() as *const u8,
                (command.len() * mem::size_of::<u16>()) as u32,
            )
        };
        unsafe { RegCloseKey(key) };
        if status != ERROR_SUCCESS {
            return Err(anyhow!(
                "could not write HKCU\\{RUN_KEY}\\{RUN_VALUE}: {}",
                win32(status)
            ));
        }
        return Ok(());
    }

    // Unchecking opens rather than creates: removing an entry that was never
    // written must not leave an empty `Run` key behind as proof somebody clicked.
    let mut key: HKEY = ptr::null_mut();
    let status =
        unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, sub_key.as_ptr(), 0, RUN_ACCESS, &mut key) };
    if status == ERROR_FILE_NOT_FOUND || status == ERROR_PATH_NOT_FOUND {
        return Ok(()); // No key, so no entry: already what was asked for.
    }
    if status != ERROR_SUCCESS {
        return Err(anyhow!("could not open HKCU\\{RUN_KEY}: {}", win32(status)));
    }
    let status = unsafe { RegDeleteValueW(key, value_name.as_ptr()) };
    unsafe { RegCloseKey(key) };
    // The same answer as above, one level down: "nothing to remove" is the state
    // the box asks for, not a failure to put in the status line.
    if status != ERROR_SUCCESS && status != ERROR_FILE_NOT_FOUND {
        return Err(anyhow!(
            "could not remove HKCU\\{RUN_KEY}\\{RUN_VALUE}: {}",
            win32(status)
        ));
    }
    Ok(())
}

/// The command the Run key holds for monswitch: the path in double quotes. That
/// key is parsed as a command line, so an unquoted `C:\Users\Kim My\monswitch.exe`
/// starts a program called `C:\Users\Kim` with an argument, and nothing appears to
/// happen at login. Every launcher quotes it for that reason.
fn run_command_for(path: &str) -> String {
    format!("\"{path}\"")
}

/// This executable's own path, which is what the Run entry has to point at: no
/// installer and no copy step, the entry names the binary that is running, so
/// moving the file means ticking the box once more after the move.
///
/// `GetModuleFileNameW` reports a full buffer by returning its size, and on recent
/// Windows may return a length larger than the buffer it was given, so the length
/// is clamped to what was actually written and the buffer grows until it fits.
fn exe_path() -> Result<String> {
    // The handle the process was started from. `GetModuleFileNameW` also accepts a
    // null handle for "the exe", and both mean the same thing here; the explicit
    // one is what the API's own examples pass, so that is what this does.
    let module = unsafe { GetModuleHandleW(ptr::null()) };
    let mut units = 264usize;
    loop {
        let mut buf = vec![0u16; units];
        let written =
            unsafe { GetModuleFileNameW(module, buf.as_mut_ptr() as PWSTR, units as u32) };
        if written == 0 {
            return Err(anyhow!("could not find this executable: {}", unsafe {
                win32(GetLastError())
            }));
        }
        let len = (written as usize).min(units);
        if written as usize >= units {
            if units > 32_768 {
                return Err(anyhow!("this executable's path is too long to run"));
            }
            units *= 2;
            continue;
        }
        return Ok(String::from_utf16_lossy(&buf[..len]));
    }
}

/// monswitch's Run value, or `None` when there is no entry to compare against.
/// The buffer grows while the registry says it is too small: the command is a path
/// the user chose, so no fixed size is safe.
fn run_command() -> Result<Option<String>> {
    let sub_key = wide(RUN_KEY);
    let value_name = wide(RUN_VALUE);
    let mut units = 264usize;
    loop {
        let mut buf = vec![0u16; units];
        let mut bytes = (units * mem::size_of::<u16>()) as u32;
        let status = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                sub_key.as_ptr(),
                value_name.as_ptr(),
                RRF_RT_REG_SZ,
                ptr::null_mut(),
                buf.as_mut_ptr().cast::<c_void>(),
                &mut bytes,
            )
        };
        if status == ERROR_MORE_DATA {
            if units > 32_768 {
                return Err(anyhow!("the Run entry is too long to read"));
            }
            units *= 2;
            continue;
        }
        if status == ERROR_FILE_NOT_FOUND || status == ERROR_PATH_NOT_FOUND {
            return Ok(None);
        }
        if status != ERROR_SUCCESS {
            return Err(anyhow!(
                "could not read HKCU\\{RUN_KEY}\\{RUN_VALUE}: {}",
                win32(status)
            ));
        }
        // `bytes` counts what was written including the stored terminator, so the
        // text is everything before it; `trim_end_matches` drops it whatever the
        // registry decided to report.
        let len = ((bytes as usize) / mem::size_of::<u16>()).min(units);
        let text = String::from_utf16_lossy(&buf[..len]);
        return Ok(Some(text.trim_end_matches('\0').to_string()));
    }
}

/// A `WIN32_ERROR` in a form the user can quote. The registry calls return these
/// directly, and the status line is three lines tall, so the number beats a
/// `FormatMessageW` call and a second sentence.
fn win32(status: WIN32_ERROR) -> String {
    format!("Windows error {status}")
}

/// Take everything the workers left behind and push it into the controls. The
/// whole queue goes at once, so two reads finishing together both reach the
/// screen instead of the second message finding nothing to do.
unsafe fn job_done(dialog: HWND, app: &mut App) {
    let taken = mem::take(
        &mut *app
            .jobs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()),
    );
    for job in taken {
        match job {
            JobResult::DisplayList(Ok(displays)) => {
                app.read_done(dialog, Read::Monitors);
                app.displays = displays;
                app.fill_monitors(dialog);
            }
            JobResult::Targets(Ok(targets)) => {
                app.read_done(dialog, Read::Targets);
                app.targets = targets;
                app.fill_targets(dialog);
            }
            JobResult::Applied(Ok(panel)) => {
                let value = app.saved_cfg.target_input;
                app.say(dialog, format!("switched to {}", vesa::describe(value)));
                // The panel, in the log: a status line the user has read is no use
                // an hour later, and two identical panels otherwise log exactly the
                // same sentence.
                log(&format!(
                    "switched input to {target} on {panel}",
                    target = vesa::describe(value),
                ));
            }
            // The read is over either way, and the failure is the more important
            // thing to say: it goes up even if it has just overwritten the other
            // read's line, which the other read will not take back (`say` has
            // taken the line out of the reads' hands).
            JobResult::DisplayList(Err(e)) => {
                app.read_done(dialog, Read::Monitors);
                app.say(dialog, e)
            }
            JobResult::Targets(Err(e)) => {
                app.read_done(dialog, Read::Targets);
                app.say(dialog, e)
            }
            JobResult::Applied(Err(e)) => app.say(dialog, format!("switch failed: {e}")),
        }
    }
}

/// The tray callback. The low word of `lParam` is the mouse message: with the
/// default (version 0) notification format the shell puts the click there and the
/// icon id in the high word.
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

/// Add (`NIM_ADD`) or remove (`NIM_DELETE`) the tray icon. Both build the
/// descriptor from scratch: it is a few fields and a tooltip, and caching it
/// would only be another way for the two calls to drift apart.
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
        // Message, image and tooltip: no balloon, no versioned notification
        // format, which is what keeps the click in `lParam`'s low word.
        uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
        uCallbackMessage: WM_TRAY,
        hIcon: hicon,
        ..Default::default()
    };
    for (slot, unit) in icon.szTip.iter_mut().zip(wide(APP_TITLE)) {
        *slot = unit;
    }
    Shell_NotifyIconW(op, &icon) == TRUE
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

/// Put the window away. The hotkey is re-registered on the way out rather than
/// left to whatever `SW_HIDE` does to the focus: if the capture field still had
/// it, the combo is unregistered, and a tray app whose hotkey died because
/// somebody clicked the X is the exact failure this design is not allowed to
/// have. `resume` is a no-op when the combo is already live.
unsafe fn hide(dialog: HWND) {
    if let Some(app) = app_mut(dialog)
        && let Err(e) = app.hotkeys.resume()
    {
        app.say(dialog, e.to_string());
    }
    ShowWindow(dialog, SW_HIDE);
}

/// "Switch now": the menu's job is to start it, the worker's to write the
/// monitor. `delay_ms` is deliberately not waited here - that grace period exists
/// for the hotkey, whose keys are still down when it fires.
unsafe fn switch_now(dialog: HWND, app: &mut App) {
    let cfg = app.saved_cfg.clone();
    // The same refusal Save and the CLI apply: 0 is the template's "unset", and on
    // some panels writing 0 to Input Select means no source at all.
    if cfg.target_input == 0 {
        app.say(
            dialog,
            "target_input is 0: pick the input the other machine uses",
        );
        return;
    }
    app.say(
        dialog,
        format!("switching to {}", vesa::describe(cfg.target_input)),
    );
    spawn_job(dialog, app, move || {
        JobResult::Applied(ddc::apply(&cfg).map_err(|e| format!("{e:#}")))
    });
}

/// The monitor combo's items, off the UI thread.
unsafe fn read_monitors(dialog: HWND, app: &mut App) {
    app.read_started(dialog, Read::Monitors);
    spawn_job(dialog, app, || {
        JobResult::DisplayList(ddc::list_displays().map_err(|e| format!("{e:#}")))
    });
}

/// The selected monitor's current input and declared input list.
unsafe fn read_targets(dialog: HWND, app: &mut App) {
    app.read_started(dialog, Read::Targets);
    let pattern = app.cfg.monitor.clone();
    spawn_job(dialog, app, move || {
        JobResult::Targets(ddc::read_targets(pattern.as_deref()).map_err(|e| format!("{e:#}")))
    });
}

/// Run `work` on its own thread and post [`WM_JOBS`] when it is done.
///
/// A thread per request rather than a queue worker: two reads legitimately overlap
/// when the dialog opens, and a panel that has stopped answering must not be able
/// to stall the other one. The result is queued before the post, so the UI thread
/// can never see a message whose payload is not there yet.
fn spawn_job(dialog: HWND, app: &App, work: impl FnOnce() -> JobResult + Send + 'static) {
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
            let app = &mut *(state as *mut App);
            // The registration goes first: pressing the new keys while the old
            // combo is live would switch the monitor mid-capture and move the
            // keyboard to the other machine before the field saw a single key.
            app.hotkeys.suspend();
            app.say(
                GetParent(hwnd),
                "press the combo, or Esc to keep the current one",
            );
            DefSubclassProc(hwnd, msg, wparam, lparam)
        }
        WM_KILLFOCUS => {
            let app = &mut *(state as *mut App);
            // Reaching the end of a capture is any way out of the field: another
            // control, Save, or closing the window.
            if let Err(e) = app.hotkeys.resume() {
                app.say(GetParent(hwnd), e.to_string());
            }
            DefSubclassProc(hwnd, msg, wparam, lparam)
        }
        WM_KEYDOWN | WM_SYSKEYDOWN => {
            let app = &mut *(state as *mut App);
            let vk = wparam as u32;
            if vk == VK_ESCAPE as u32 {
                app.capture = None;
                app.fill_hotkey(GetParent(hwnd));
                return 0;
            }
            // A bare Tab is the way out of the field: `WM_GETDLGCODE` asked for it,
            // so the dialog manager will not move the focus for us, and a capture
            // box you can only leave with a mouse is a trap. Tab with a modifier
            // still records, because that is a usable combo.
            if vk == VK_TAB as u32 && !any_modifier() {
                SendMessageW(GetParent(hwnd), WM_NEXTDLGCTL, 0, 0);
                return 0;
            }
            if let Some(combo) = combo_from_key(vk) {
                if !any_modifier() {
                    // A global hotkey with no modifier steals that key from every
                    // window on the desktop, including the one being typed in.
                    app.say(GetParent(hwnd), "add Ctrl, Alt, Shift or Win to it");
                } else {
                    // The config's own syntax goes into `capture`, the short form
                    // into the field: what is shown is not what gets saved.
                    let shown = combo.display();
                    app.capture = Some(combo);
                    app.fill_hotkey(GetParent(hwnd));
                    app.say(GetParent(hwnd), format!("{shown} - press Save to apply"));
                }
            } else if !is_modifier(vk) {
                // Silence here would look like a dead field: a modifier on its own
                // is still on the way to a combo, but the numpad, the media keys
                // and the IME keys never will be.
                app.say(
                    GetParent(hwnd),
                    "that key has no name in a combo: use a letter, a digit, F1-F24 or an arrow",
                );
            }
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

/// The text of an edit, or of a combo's edit half. 256 units is far past what
/// an input number, typed decimal or hex, can hold.
unsafe fn control_text(dialog: HWND, id: c_int) -> String {
    let mut buf = [0u16; 256];
    let len = GetDlgItemTextW(dialog, id, buf.as_mut_ptr() as PWSTR, buf.len() as i32) as usize;
    String::from_utf16_lossy(&buf[..len.min(buf.len())])
}

/// UTF-16 with the terminator every `...W` call wants. The `Vec` owns the buffer
/// for exactly as long as the pointer is in flight.
fn wide(text: &str) -> Vec<u16> {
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
