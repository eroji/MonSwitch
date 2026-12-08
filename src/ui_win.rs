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
//! One button is about where the exe lives rather than what it is configured to do.
//! Run from `%LOCALAPPDATA%\Programs\MonSwitch` and it offers to take that install
//! apart; run it from anywhere else - a downloaded file in Downloads, say - and it
//! offers to copy itself there, point the login entry at the copy and put a
//! Start-menu entry beside it. Per-user only: no elevation, no MSI, nothing
//! machine-wide.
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
use std::fs;
use std::mem;
use std::os::raw::c_int;
use std::path::Path;
use std::path::PathBuf;
use std::ptr;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{Arc, Mutex};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_PATH_NOT_FOUND,
    ERROR_SUCCESS, FALSE, GetLastError, HANDLE, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT,
    RPC_E_CHANGED_MODE, S_FALSE, S_OK, TRUE, WIN32_ERROR, WPARAM,
};
use windows_sys::Win32::Storage::FileSystem::{MOVEFILE_DELAY_UNTIL_REBOOT, MoveFileExW};
use windows_sys::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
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
    DefSubclassProc, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIM_ADD, NIM_DELETE,
    NIM_MODIFY, NIM_SETVERSION, NOTIFY_ICON_MESSAGE, NOTIFYICON_VERSION, NOTIFYICONDATAW,
    SetWindowSubclass, Shell_NotifyIconW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, BM_GETCHECK, BM_SETCHECK, CB_ADDSTRING, CB_GETCURSEL, CB_RESETCONTENT,
    CB_SETCURSEL, CBN_SELCHANGE, CreateDialogParamW, CreatePopupMenu, DLGC_WANTALLKEYS,
    DestroyMenu, DestroyWindow, DispatchMessageW, FindWindowW, GetCursorPos, GetDlgItem,
    GetDlgItemTextW, GetMessageW, GetParent, GetWindowLongPtrW, HMENU, IDCANCEL, IDYES,
    IsDialogMessageW, IsIconic, LoadIconW, MB_ICONERROR, MB_ICONINFORMATION, MB_ICONQUESTION,
    MB_OK, MB_YESNO, MESSAGEBOX_RESULT, MF_SEPARATOR, MF_STRING, MSG, MessageBoxW, PostMessageW,
    PostQuitMessage, SC_MINIMIZE, SW_HIDE, SW_RESTORE, SW_SHOW, SWP_NOACTIVATE, SWP_NOZORDER,
    SendDlgItemMessageW, SendMessageW, SetDlgItemTextW, SetForegroundWindow, SetWindowLongPtrW,
    SetWindowPos, ShowWindow, TPM_RETURNCMD, TPM_RIGHTBUTTON, TRACK_POPUP_MENU_FLAGS,
    TrackPopupMenu, TranslateMessage, WINDOW_LONG_PTR_INDEX, WM_APP, WM_CLOSE, WM_COMMAND,
    WM_CONTEXTMENU, WM_DESTROY, WM_DPICHANGED, WM_GETDLGCODE, WM_INITDIALOG, WM_KEYDOWN,
    WM_KILLFOCUS, WM_LBUTTONDBLCLK, WM_NCDESTROY, WM_NEXTDLGCTL, WM_NULL, WM_RBUTTONUP,
    WM_SETFOCUS, WM_SYSCOMMAND, WM_SYSKEYDOWN,
};
use windows_sys::core::{BOOL, GUID, HRESULT, PCWSTR, PWSTR};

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
const IDC_INSTALL: c_int = 1012;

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

/// Where a per-user install puts the binary: `%LOCALAPPDATA%\Programs\MonSwitch`.
/// `Programs` under `LocalAppData` is where every other per-user app goes, it needs
/// no elevation, and it is the folder the README has always told people to move the
/// exe to by hand - which is also what decides the button's label, so the two can
/// never disagree about what "installed" means.
const INSTALL_FOLDER: &str = r"Programs\MonSwitch";
/// The installed binary's name, whatever the downloaded file was called: the name
/// the app ships under, the one the Start-menu entry points at, and the one the
/// uninstall finds its own file by.
const INSTALL_EXE: &str = "MonSwitch.exe";
/// The per-user Start menu, `%APPDATA%\Microsoft\Windows\Start Menu\Programs`,
/// relative to the roaming app-data folder. Not the all-users one: that needs
/// elevation, and this install deliberately does not.
const START_MENU: &str = r"Microsoft\Windows\Start Menu\Programs";
/// What the one button says, two ways. Both carry the ellipsis because neither
/// action is finished by the click: each one asks first, and the dialog that asks
/// is the point of the button.
const INSTALL_LABEL: &str = "Install\u{2026}";
const UNINSTALL_LABEL: &str = "Uninstall\u{2026}";
/// `CLSID_ShellLink`, `IID_IShellLinkW` and `IID_IPersistFile`. windows-sys 0.61
/// exports the shell's class ids and none of its interfaces, so the three the
/// Start-menu entry needs are spelled out here from the SDK headers, and used with
/// the two vtables declared beside them below.
const CLSID_SHELL_LINK: GUID = GUID::from_u128(0x00021401_0000_0000_c000_000000000046);
const IID_ISHELL_LINK: GUID = GUID::from_u128(0x000214f9_0000_0000_c000_000000000046);
const IID_IPERSIST_FILE: GUID = GUID::from_u128(0x0000010b_0000_0000_c000_000000000046);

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
/// contract with `FindWindowW` as much as a label.
const APP_TITLE: &str = "MonSwitch";

/// Single-instance lock name. `Local\` is per-session on purpose: two users on
/// one machine each own a keyboard, so each gets to own a monswitch.
const INSTANCE_MUTEX: &str = "Local\\monswitch";

/// The same lock's handle, kept so an install can hand it to the copy it starts
/// (see [`release_single_instance`]). Otherwise held until exit on purpose, because
/// letting go of it mid-run would allow a third copy beside this one.
static SINGLE_INSTANCE: AtomicIsize = AtomicIsize::new(0);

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
    /// A combo the user captured and has not saved yet.
    capture: Option<KeyCombo>,
    /// Results waiting for the UI thread. A queue rather than a one-slot cell
    /// because the dialog opens two reads at once, and one slot would let the
    /// second overwrite the first before anyone looked at either.
    jobs: Arc<Mutex<Vec<JobResult>>>,
}

impl App {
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
        // Likewise the one button whose meaning is where this exe is running from.
        fill_install(dialog);
        // Nothing is shown for the target yet: with no read in hand there is no list
        // to fill and no number this app can claim about the panel, so the field is
        // empty and carries its hint, and the current input says unknown. A monitor
        // that never answers leaves exactly that behind, which is the dialog admitting
        // it did not read anything. The monitor combo is left empty on purpose for the
        // same reason - its entries are what the read is for.
        self.fill_targets(dialog);
        read_monitors(self, dialog);
        read_targets(self, dialog);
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

        // The Start-menu shortcut an install creates is a COM object, and COM is
        // initialised per thread, so this is the one call, on the one thread that
        // will ever make a shortcut. `S_OK` (apartment now up) and `S_FALSE` (this
        // thread already had one) are both success, and so is `RPC_E_CHANGED_MODE`:
        // something already in this process chose a different model, and the link
        // object works in the apartment that won. Anything else is logged rather
        // than fatal - an app that cannot add a Start-menu entry is a worse
        // outcome than a Start menu with one entry missing, and the install reports
        // that step by itself when the object cannot be created. There is no
        // `CoUninitialize`: the thread this belongs to lives as long as the process
        // does, and exit releases the apartment.
        let apartment = CoInitializeEx(ptr::null(), COINIT_APARTMENTTHREADED as u32);
        if apartment != S_OK && apartment != S_FALSE && apartment != RPC_E_CHANGED_MODE {
            log(&format!(
                "no COM apartment on the UI thread: {}",
                hresult(apartment)
            ));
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
/// and process exit closes it for us. The install is the one moment giving it up
/// early is right, and [`release_single_instance`] is where that happens.
unsafe fn second_instance() -> bool {
    let name = wide(INSTANCE_MUTEX);
    let mutex = CreateMutexW(ptr::null(), TRUE, name.as_ptr());
    // A null handle is some other failure (a denied kernel object, no memory):
    // starting anyway beats refusing to run over a lock we could not read. The
    // value of `GetLastError` is only meaningful here, immediately after the call.
    if mutex.is_null() || GetLastError() != ERROR_ALREADY_EXISTS {
        // This copy is the running one, so its handle goes where the install can
        // reach it. A null one stores as 0, which is what "no lock" already means.
        SINGLE_INSTANCE.store(mutex as isize, Ordering::Relaxed);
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

/// Let go of the single-instance lock before starting the installed copy. Without
/// this the new process finds the lock held by this one, asks this window to show
/// itself and quits without becoming anything, so an install that worked would look
/// exactly like one that did nothing. Only the hand-over path calls it, and only
/// once: after this the process is on its way out either way.
fn release_single_instance() {
    let handle = SINGLE_INSTANCE.swap(0, Ordering::Relaxed);
    if handle != 0 {
        unsafe { CloseHandle(handle as HANDLE) };
    }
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
            // open it is that something was just plugged in or switched. The login
            // entry is deliberately not re-read here: it is read once at
            // `WM_INITDIALOG`, and an unticked-but-unsaved box then survives a
            // hide/show like an unsaved edit does.
            if let Some(app) = app_mut(dialog) {
                read_monitors(app, dialog);
                read_targets(app, dialog);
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
            // Install and Uninstall: one button, a conversation of its own. It asks,
            // works, and says what happened, and its prompts pump messages at
            // moments where a borrowed `App` would be a hazard - a Quit answered
            // inside one of them frees the state under the flow. So nothing here
            // borrows it, and no field of the dialog matters: what the button does
            // is decided by where the exe is running from, not by what is typed in.
            (IDC_INSTALL, _) => {
                install_button(dialog);
                None
            }
            // Esc puts the window away. The X is `WM_CLOSE` and quits; a key that
            // ended the process from inside a text field would be a trap.
            (IDCANCEL, _) => app_mut(dialog).and_then(|app| hide(app, dialog, false)),
            // Another monitor is another input list, so it gets read again.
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
            match set_autostart(autostart_checked(dialog)) {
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
/// Install and uninstall write the same slot through the same two helpers, with a
/// path of their own choosing.
fn set_autostart(enable: bool) -> Result<()> {
    if enable {
        let path = exe_path()?;
        write_run_value(&run_command_for(&path))
    } else {
        remove_run_value()
    }
}

/// Write monswitch's [`RUN_KEY`] entry, with `command` as its value. Taking the
/// whole command line is what lets the login entry name a binary that is not this
/// one: Save passes the running exe, an install passes the copy it just made.
fn write_run_value(command: &str) -> Result<()> {
    let sub_key = wide(RUN_KEY);
    let value_name = wide(RUN_VALUE);
    let command = wide(command);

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
    Ok(())
}

/// Remove monswitch's entry from [`RUN_KEY`]. Unchecking the box calls it, and so
/// does the uninstall.
fn remove_run_value() -> Result<()> {
    let sub_key = wide(RUN_KEY);
    let value_name = wide(RUN_VALUE);

    // Removing opens rather than creates: removing an entry that was never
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
    // the box asks for, not a failure to interrupt the user about.
    if status != ERROR_SUCCESS && status != ERROR_FILE_NOT_FOUND {
        return Err(anyhow!(
            "could not remove HKCU\\{RUN_KEY}\\{RUN_VALUE}: {}",
            win32(status)
        ));
    }
    Ok(())
}

/// The command the Run key holds for monswitch: the path in double quotes, then
/// `--tray`. That key is parsed as a command line, so an unquoted
/// `C:\Users\Kim My\monswitch.exe` starts a program called `C:\Users\Kim` with an
/// argument, and nothing appears to happen at login; every launcher quotes it for
/// that reason. `--tray` is there because a thing that starts itself at every login
/// has no business covering the screen: the same binary double-clicked opens the
/// window, which is what clicking an icon means.
fn run_command_for(path: &str) -> String {
    format!("\"{path}\" --tray")
}

/// This executable's own path: what the login entry points at when the checkbox
/// saves it, what an install copies, and what an uninstall schedules for deletion.
/// The checkbox names the binary that is running, so moving the file means ticking
/// the box once more from the new place - or installing, which puts a copy where it
/// will not be moved from.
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
/// directly, and a dialog is a poor place for a sentence the user cannot do
/// anything with, so the number beats a `FormatMessageW` call and whatever second
/// line it would bring with it.
fn win32(status: WIN32_ERROR) -> String {
    format!("Windows error {status}")
}

// ---- install / uninstall --------------------------------------------------

/// The folder a per-user install owns, or `None` when Windows has no
/// `%LOCALAPPDATA%` for this process (a service session, a stripped environment).
/// Every install path in this file goes through here so they cannot drift apart.
fn install_dir() -> Option<PathBuf> {
    dirs::data_local_dir().map(|local| local.join(INSTALL_FOLDER))
}

/// The binary an install creates: `<install dir>\MonSwitch.exe`.
fn installed_exe() -> Option<PathBuf> {
    install_dir().map(|dir| dir.join(INSTALL_EXE))
}

/// The Start-menu entry, `%APPDATA%\Microsoft\Windows\Start Menu\Programs\MonSwitch.lnk`,
/// named after what the user reads in the menu rather than after the file on disk.
fn start_menu_link() -> Option<PathBuf> {
    dirs::data_dir().map(|appdata| appdata.join(START_MENU).join(format!("{APP_TITLE}.lnk")))
}

/// Is the running binary the installed one? That single question is what the
/// button's label and its action both answer, so the comparison is the one Windows
/// makes: paths differing only in case are the same path. The folder's case is not
/// academic either - the README has always spelled it `monswitch` and the install
/// writes `MonSwitch`.
fn running_installed() -> bool {
    let (Some(installed), Ok(running)) = (installed_exe(), exe_path()) else {
        return false;
    };
    running.eq_ignore_ascii_case(&installed.display().to_string())
}

/// `WM_INITDIALOG`: the label of the one control that changes with where the exe
/// sits. The sibling of [`fill_autostart`]: it reports the machine's state, not the
/// config's, and the click is what changes the machine.
unsafe fn fill_install(dialog: HWND) {
    let label = wide(if running_installed() {
        UNINSTALL_LABEL
    } else {
        INSTALL_LABEL
    });
    SetDlgItemTextW(dialog, IDC_INSTALL, label.as_ptr());
}

/// `IShellLinkW`'s vtable. windows-sys 0.61 exports the shell's class ids and none
/// of its interfaces, so the layout is declared here, in the order `shobjidl_core.h`
/// declares the methods. Only the slots this file calls are typed as functions; the
/// rest are pointer-sized holes - never read, present so the offsets of the calls
/// below are the ones the header gives them, exactly as the bindings crate itself
/// spells the methods it does not bind.
#[repr(C)]
#[allow(dead_code)]
struct ShellLinkVtbl {
    query_interface: unsafe extern "system" fn(
        this: *mut c_void,
        iid: *const GUID,
        out: *mut *mut c_void,
    ) -> HRESULT,
    add_ref: unsafe extern "system" fn(this: *mut c_void) -> u32,
    release: unsafe extern "system" fn(this: *mut c_void) -> u32,
    get_path: usize,
    get_idlist: usize,
    set_idlist: usize,
    get_description: usize,
    set_description: unsafe extern "system" fn(this: *mut c_void, text: PCWSTR) -> HRESULT,
    get_working_directory: usize,
    set_working_directory: unsafe extern "system" fn(this: *mut c_void, dir: PCWSTR) -> HRESULT,
    get_arguments: usize,
    set_arguments: unsafe extern "system" fn(this: *mut c_void, args: PCWSTR) -> HRESULT,
    get_hotkey: usize,
    set_hotkey: usize,
    get_show_cmd: usize,
    set_show_cmd: usize,
    get_icon_location: usize,
    set_icon_location: usize,
    set_relative_path: usize,
    resolve: usize,
    set_path: unsafe extern "system" fn(this: *mut c_void, path: PCWSTR) -> HRESULT,
}

/// `IPersistFile`'s vtable: `IUnknown`, then the one method of `IPersist`, then its
/// own five in declaration order (`IsDirty`, `Load`, `Save`, `SaveCompleted`,
/// `GetCurFile`).
#[repr(C)]
#[allow(dead_code)]
struct PersistFileVtbl {
    query_interface: unsafe extern "system" fn(
        this: *mut c_void,
        iid: *const GUID,
        out: *mut *mut c_void,
    ) -> HRESULT,
    add_ref: unsafe extern "system" fn(this: *mut c_void) -> u32,
    release: unsafe extern "system" fn(this: *mut c_void) -> u32,
    get_class_id: usize,
    is_dirty: usize,
    load: usize,
    save: unsafe extern "system" fn(this: *mut c_void, file: PCWSTR, remember: BOOL) -> HRESULT,
    save_completed: usize,
    get_cur_file: usize,
}

/// Put a Start-menu entry for `target` at `link`, the way Explorer makes one: the
/// shell's own link object, its fields filled, the file written through
/// `IPersistFile`. Doing it by hand instead (the `.lnk` format is a shell item list)
/// is how a shortcut ends up pointing at nothing after a Windows update.
///
/// `unsafe` because it talks to COM, which needs the apartment `run()` asked for on
/// this thread. The object is created, used and released here and never escapes.
unsafe fn create_shortcut(link: &Path, target: &Path, working_dir: &Path) -> Result<()> {
    let mut object: *mut c_void = ptr::null_mut();
    let status = CoCreateInstance(
        &CLSID_SHELL_LINK,
        ptr::null_mut(),
        CLSCTX_INPROC_SERVER,
        &IID_ISHELL_LINK,
        &mut object,
    );
    if status != S_OK || object.is_null() {
        return Err(anyhow!(
            "could not create a shell link: {}",
            hresult(status)
        ));
    }
    // Its own function so an early return inside it cannot skip the `release` in the
    // caller: this process runs for weeks, and a leaked link object per click of a
    // button is a leak someone would have to explain.
    let written = fill_shortcut(object, link, target, working_dir);
    // A COM object is a pointer to its vtable pointer: two derefs to reach a slot,
    // here and in `fill_shortcut`.
    let vtbl = &**(object as *mut *const ShellLinkVtbl);
    (vtbl.release)(object);
    written
}

/// The four fields the entry needs, then the file. Every failure names the method
/// that gave it back, because "the shortcut failed" is not a thing to act on.
unsafe fn fill_shortcut(
    object: *mut c_void,
    link: &Path,
    target: &Path,
    working_dir: &Path,
) -> Result<()> {
    let link_vtbl = &**(object as *mut *const ShellLinkVtbl);
    let target_w = wide(&target.display().to_string());
    // The install folder as the working directory, so a copy started from the menu
    // is no different from one started by double-clicking it in Explorer.
    let dir_w = wide(&working_dir.display().to_string());
    let title_w = wide(APP_TITLE);
    // Set to nothing explicitly: no argument is the double-click case, which is
    // what a Start-menu entry is, and saying so here is cheaper than a reader
    // wondering whether the link inherits something from the shell.
    let no_arguments = wide("");
    checked(
        (link_vtbl.set_path)(object, target_w.as_ptr()),
        "IShellLinkW::SetPath",
    )?;
    checked(
        (link_vtbl.set_working_directory)(object, dir_w.as_ptr()),
        "IShellLinkW::SetWorkingDirectory",
    )?;
    checked(
        (link_vtbl.set_description)(object, title_w.as_ptr()),
        "IShellLinkW::SetDescription",
    )?;
    checked(
        (link_vtbl.set_arguments)(object, no_arguments.as_ptr()),
        "IShellLinkW::SetArguments",
    )?;

    // The Programs folder exists in any profile that has ever had a Start menu, and
    // `IPersistFile::Save` makes no directories of its own, so the rare one without
    // it is made first rather than written into an error. Before the interface is
    // asked for, so a failure here cannot leave that one unreleased.
    if let Some(parent) = link.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| anyhow!("could not create {}: {e}", parent.display()))?;
    }
    let mut file: *mut c_void = ptr::null_mut();
    let status = (link_vtbl.query_interface)(object, &IID_IPERSIST_FILE, &mut file);
    if status != S_OK || file.is_null() {
        return Err(anyhow!(
            "the shell link has no IPersistFile: {}",
            hresult(status)
        ));
    }
    let link_w = wide(&link.display().to_string());
    let file_vtbl = &**(file as *mut *const PersistFileVtbl);
    // `TRUE` asks the object to remember the file name, which is what a caller that
    // meant to save twice needs; here it is only the documented shape of the call.
    let status = (file_vtbl.save)(file, link_w.as_ptr(), TRUE);
    (file_vtbl.release)(file);
    if status != S_OK {
        return Err(anyhow!(
            "could not write {}: {}",
            link.display(),
            hresult(status)
        ));
    }
    Ok(())
}

/// Turn a failing `HRESULT` into the sentence the user needs: which call, which
/// number. See [`win32`] for why the number is printed and not translated.
fn checked(status: HRESULT, what: &str) -> Result<()> {
    if status == S_OK {
        return Ok(());
    }
    Err(anyhow!("{what} failed: {}", hresult(status)))
}

/// An `HRESULT` in the form a support question quotes. Negative decimal is the
/// useless version of this, so the number is shown as the facility/code it is.
fn hresult(status: HRESULT) -> String {
    format!("Windows error 0x{:08X}", status as u32)
}

/// The button's two directions, chosen by where this exe is running from: a copy
/// in its install folder offers to take itself away, anything else offers to put
/// itself somewhere permanent.
unsafe fn install_button(dialog: HWND) {
    if running_installed() {
        uninstall(dialog);
    } else {
        install(dialog);
    }
}

/// Copy the running exe into [`INSTALL_FOLDER`], point the login entry and the
/// Start menu at the copy, and offer to hand the session over to it. Nothing here
/// asks for elevation: the folder, the `HKCU` value and the per-user Start menu are
/// all this user's own, which is the whole point of a per-user install.
///
/// The order is the one with the least to explain. No folder or no copy stops
/// everything, because nothing is installed yet; the registry and the shortcut are
/// reported and then worked around, because a half install the user has been told
/// about is worth more than a silent rollback of a file they did not know had been
/// copied.
unsafe fn install(dialog: HWND) {
    let (Some(dir), Some(installed), Ok(source)) = (install_dir(), installed_exe(), exe_path())
    else {
        error_dialog(
            dialog,
            "Windows did not give this process a folder to install into",
        );
        return;
    };
    // The resolved folder, not `%LOCALAPPDATA%`: the user is agreeing to a place they
    // can open in Explorer afterwards, and an environment variable is not one.
    let question = format!(
        "Install {APP_TITLE} to {} and start it with Windows?",
        dir.display()
    );
    if ask(dialog, &question) != IDYES || !alive(dialog) {
        return;
    }

    // The folder and the binary, the only two steps that stop everything: with no
    // copy there is nothing installed to report on. The running image is copied,
    // never moved or deleted - this process is executing it, Windows lets the file be
    // read while it runs, and the file the user downloaded stays where they put it.
    if let Err(e) = fs::create_dir_all(&dir) {
        error_dialog(
            dialog,
            &format!("install failed: could not create {}: {e}", dir.display()),
        );
        return;
    }
    if let Err(e) = fs::copy(&source, &installed) {
        error_dialog(
            dialog,
            &format!(
                "install failed: could not copy {source} to {}: {e}",
                installed.display()
            ),
        );
        return;
    }
    log(&format!("installed {source} as {}", installed.display()));

    // What went wrong after the copy. Kept to be said once, before the next
    // question, so a failure cannot be mistaken for part of it.
    let mut problems: Vec<String> = Vec::new();
    // The login entry, now naming the *installed* copy rather than this one, and
    // through the same writer Save uses: one slot, one shape of value, whatever
    // route the user took to fill it.
    if let Err(e) = write_run_value(&run_command_for(&installed.display().to_string())) {
        problems.push(format!("the login entry was not written: {e:#}"));
    }
    match start_menu_link() {
        Some(link) => {
            if let Err(e) = create_shortcut(&link, &installed, &dir) {
                problems.push(format!("the Start menu entry was not created: {e:#}"));
            } else {
                log(&format!("added the Start menu entry at {}", link.display()));
            }
        }
        None => problems.push("Windows did not give a Start menu to put an entry in".to_string()),
    }
    if !problems.is_empty() {
        error_dialog(dialog, &problems.join("\n"));
        if !alive(dialog) {
            return;
        }
    }
    // The box reports what `HKCU\..\Run` holds, and that changed underneath it: a
    // tick that still says "this exe" would be a lie with a Save behind it.
    fill_autostart(dialog);

    if ask(dialog, "Start the installed copy now?") != IDYES {
        if !alive(dialog) {
            return;
        }
        note_dialog(
            dialog,
            &format!(
                "{APP_TITLE} is installed. This copy keeps running; the next launch should come \
                 from the Start menu, or from Windows at the next login."
            ),
        );
        return;
    }
    if !alive(dialog) {
        return;
    }
    // The lock goes before the spawn, not at exit: the new copy would find it held,
    // ask this window to show itself and quit, and an install that worked would look
    // like one that did nothing.
    release_single_instance();
    // No arguments at all: that is the double-click case, so the copy the user has
    // just installed opens its window and the hand-over is visible.
    match std::process::Command::new(&installed)
        .current_dir(&dir)
        .spawn()
    {
        Err(e) => {
            error_dialog(
                dialog,
                &format!("installed, but the installed copy did not start: {e}"),
            );
            // Honest, and only true on this path: this copy keeps running and owns
            // the hotkey, but it no longer owns the lock, so a second copy could now
            // start beside it until this one exits.
            log("install: started without its single-instance lock after a failed spawn");
        }
        Ok(_) => {
            // Out through the tray menu's door: the icon goes, the state goes, the
            // pump ends, and the hotkey registration goes with the process. Staying
            // alive would mean two copies owning the same keys in turn.
            log("install: handing over to the installed copy");
            DestroyWindow(dialog);
        }
    }
}

/// Take the install back: the login entry and the Start-menu entry go now, the file
/// itself at the next restart because this very process is executing it. The config
/// is left alone - it lives in the roaming app-data folder, and somebody removing a
/// program is not somebody who has asked for their settings to be erased with it.
unsafe fn uninstall(dialog: HWND) {
    let question = format!(
        "Remove {APP_TITLE} from this PC? Your settings in {} are kept.\n\nThis copy is running, \
         so its file is deleted the next time Windows restarts.",
        config::config_dir().display()
    );
    if ask(dialog, &question) != IDYES || !alive(dialog) {
        return;
    }

    let mut problems: Vec<String> = Vec::new();
    // The login entry first: the one outcome worse than no entry is an entry that
    // tries to start a file the session manager is about to delete.
    if let Err(e) = remove_run_value() {
        problems.push(format!("the login entry was not removed: {e:#}"));
    }
    // The menu entry goes now rather than on the restart, because the Start menu is
    // where a dead entry gets clicked by accident. No entry is the state that was
    // asked for, whatever reason there was not one already.
    if let Some(link) = start_menu_link()
        && let Err(e) = fs::remove_file(&link)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        problems.push(format!("could not remove {}: {e}", link.display()));
    }
    // The running image: `MoveFileExW` with no destination is the documented ask for
    // "delete this at the next restart", and it works without elevation because the
    // pending-operations list is read from `HKCU` as well as the machine's. Asking
    // for a reboot is the honest trade - nothing else in Windows takes a file away
    // from the process that is running it.
    match exe_path() {
        Ok(path) => {
            let path_w = wide(&path);
            if MoveFileExW(path_w.as_ptr(), ptr::null(), MOVEFILE_DELAY_UNTIL_REBOOT) == FALSE {
                problems.push(format!(
                    "could not schedule {path} for deletion at the next restart: {}",
                    win32(GetLastError())
                ));
            } else {
                log(&format!(
                    "scheduled {path} for deletion at the next restart"
                ));
            }
        }
        Err(e) => problems.push(format!(
            "could not find this executable to delete it: {e:#}"
        )),
    }
    // Said while there is still a window to own the box and a pump to run it.
    if !problems.is_empty() {
        error_dialog(dialog, &problems.join("\n"));
    }
    // The icon leaves with the window (`WM_DESTROY`), which is the point: a program
    // that has been uninstalled must not leave a tray icon that still answers. The
    // empty install folder is left behind on purpose - `MoveFileEx` has no flag for
    // "and this directory too", and an empty folder off the Start menu's list is not
    // worth a second scheduled operation the user cannot see.
    log("uninstall: quitting; the file goes at the next restart");
    DestroyWindow(dialog);
}

/// A yes/no question in the app's own title bar, which is where every dialog this
/// file puts up lives.
unsafe fn ask(dialog: HWND, text: &str) -> MESSAGEBOX_RESULT {
    let text = wide(text);
    let title = wide(APP_TITLE);
    MessageBoxW(
        dialog,
        text.as_ptr(),
        title.as_ptr(),
        MB_YESNO | MB_ICONQUESTION,
    )
}

/// Is the dialog still there? Every prompt in the two flows above runs its own
/// message loop, and a Quit answered from the tray inside one of them has already
/// freed the state and ended the pump; the controls left to drive belong to a
/// window that no longer exists.
fn alive(dialog: HWND) -> bool {
    unsafe { !app_of(dialog).is_null() }
}

/// Take everything the workers left behind and push it into the controls. The
/// whole queue goes at once, so two reads finishing together both reach the
/// screen instead of the second message finding nothing to do.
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
            JobResult::DisplayList(Ok(displays)) => {
                app.displays = displays;
                app.fill_monitors(dialog);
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
            JobResult::DisplayList(Err(e)) => {
                log(&format!("could not read the monitors: {e}"));
                mark_monitors(dialog, COULD_NOT_READ);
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

/// The monitor combo's items, off the UI thread. The combo is the thing that was
/// waiting, so the combo is what says so.
unsafe fn read_monitors(app: &mut App, dialog: HWND) {
    mark_monitors(dialog, READING);
    spawn_job(app, dialog, || {
        JobResult::DisplayList(ddc::list_displays().map_err(|e| format!("{e:#}")))
    });
}

/// The selected monitor's current input and declared input list. The status names
/// the inputs because that read goes through the retried capability read and is
/// the slower of the two.
unsafe fn read_targets(app: &mut App, dialog: HWND) {
    mark_targets(dialog, READING_INPUTS);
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
/// A thread per request rather than a queue worker: two reads legitimately overlap
/// when the dialog opens, and a panel that has stopped answering must not be able
/// to stall the other one. The result is queued before the post, so the UI thread
/// can never see a message whose payload is not there yet.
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

/// The non-error sibling of [`error_dialog`]: news the user has to read that is not
/// a complaint - an install that finished while this copy kept running, and when the
/// installed one takes over. Logged by the same rule, because the box goes away and
/// the file does not.
fn note_dialog(dialog: HWND, text: &str) {
    log(text);
    let message = wide(text);
    let title = wide(APP_TITLE);
    unsafe {
        MessageBoxW(
            dialog,
            message.as_ptr(),
            title.as_ptr(),
            MB_OK | MB_ICONINFORMATION,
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
