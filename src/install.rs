//! The per-user Windows install, driven from the command line: `MonSwitch.exe
//! /install` puts the program where it belongs, `/uninstall` takes it back.
//!
//! There is no GUI here and no dialog to answer: the console is the interface,
//! every step prints what it did, and a step that failed comes back as a
//! non-zero exit. Nothing this file does starts the installed copy or stops a
//! running one - the install reports when a copy is out there and when the
//! installed one will take over instead.
//!
//! The install is per-user and needs no elevation: the folder is
//! `%LOCALAPPDATA%\Programs\MonSwitch` (where every other per-user app goes,
//! and the one the README has always told people to move the exe to by hand),
//! the login entry is the `HKCU` `Run` value, and the Start-menu entry is the
//! per-user one. No MSI, nothing machine-wide.
//!
//! The Run-key helpers are `pub` because they are not only the installer's:
//! the settings window's **Start with Windows** checkbox reads and writes the
//! same single slot through them, so the box, `/install` and `/uninstall`
//! cannot disagree about what the login entry looks like.

// Edition 2024 asks for an `unsafe { }` around every unsafe call. This module
// is registry, shell and COM from end to end, and each function states the
// same preconditions its Win32 calls require, so the claim is made once here
// rather than at every call - the same arrangement `ui_win.rs` chose.
#![allow(unsafe_op_in_unsafe_fn)]

use crate::log;
use crate::ui_win::{APP_TITLE, wide};
use anyhow::{Context, Result, anyhow, bail};
use monswitch::config;
use std::io;
use std::path::{Path, PathBuf};
use std::ptr;
use std::{fs, mem};
use windows_sys::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_PATH_NOT_FOUND, ERROR_SUCCESS, FALSE,
    GetLastError, RPC_E_CHANGED_MODE, S_FALSE, S_OK, TRUE, WIN32_ERROR,
};
use windows_sys::Win32::Storage::FileSystem::{
    DeleteFileW, MOVEFILE_DELAY_UNTIL_REBOOT, MoveFileExW,
};
use windows_sys::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
};
use windows_sys::Win32::System::LibraryLoader::{GetModuleFileNameW, GetModuleHandleW};
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE, KEY_WOW64_64KEY, REG_OPTION_NON_VOLATILE, REG_SZ,
    RRF_RT_REG_SZ, RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegGetValueW, RegOpenKeyExW,
    RegSetValueExW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::FindWindowW;
use windows_sys::core::{BOOL, GUID, HRESULT, PCWSTR, PWSTR};

/// The login-time autostart location: the key the Run dialog, Task Manager's
/// Startup tab and every other launcher write, under `HKCU` so no elevation is
/// needed and the entry belongs to whoever is logged in.
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
/// The value name within it. One per program, so this is MonSwitch's slot; a
/// second copy of the app writing a different path would land here too, which is
/// why the settings window's checkbox compares the whole command rather than
/// just its presence. Do not rename: an existing install's autostart entry is
/// under this name, and renaming it would leave the old one behind and start the
/// app twice.
const RUN_VALUE: &str = "monswitch";
/// What the Run-key handles are opened for: `KEY_SET_VALUE`, to write or delete the
/// value, and `KEY_WOW64_64KEY` because this is a 64-bit binary and the Run key has
/// one view per word size. Without the flag a 32-bit build would write the WOW64
/// view and the entry would be invisible to Task Manager, Settings and `regedit`,
/// which all read the 64-bit one; on 32-bit Windows, where there is only one view,
/// the flag is ignored. It is what every other writer of that key passes.
const RUN_ACCESS: u32 = KEY_SET_VALUE | KEY_WOW64_64KEY;

/// Where a per-user install puts the binary: `%LOCALAPPDATA%\Programs\MonSwitch`.
const INSTALL_FOLDER: &str = r"Programs\MonSwitch";
/// The installed binary's name, whatever the downloaded file was called: the name
/// the app ships under, the one the Start-menu entry points at, and the one the
/// uninstall finds its own file by.
const INSTALL_EXE: &str = "MonSwitch.exe";
/// The per-user Start menu, `%APPDATA%\Microsoft\Windows\Start Menu\Programs`,
/// relative to the roaming app-data folder. Not the all-users one: that needs
/// elevation, and this install deliberately does not.
const START_MENU: &str = r"Microsoft\Windows\Start Menu\Programs";
/// `CLSID_ShellLink`, `IID_IShellLinkW` and `IID_IPersistFile`. windows-sys 0.61
/// exports the shell's class ids and none of its interfaces, so the three the
/// Start-menu entry needs are spelled out here from the SDK headers, and used with
/// the two vtables declared beside them below.
const CLSID_SHELL_LINK: GUID = GUID::from_u128(0x00021401_0000_0000_c000_000000000046);
const IID_ISHELL_LINK: GUID = GUID::from_u128(0x000214f9_0000_0000_c000_000000000046);
const IID_IPERSIST_FILE: GUID = GUID::from_u128(0x0000010b_0000_0000_c000_000000000046);

/// Copy the running exe into [`INSTALL_FOLDER`], point the login entry and the
/// Start menu at the copy, and print each of those. Nothing asks for elevation,
/// nothing starts the copy and nothing touches a running one.
///
/// The order is the one with the least to explain. No folder or no copy stops
/// everything, because nothing is installed yet; the registry and the shortcut
/// are reported and then worked around, because a half install the console has
/// named is worth more than a silent rollback of a file that is already copied.
pub fn install() -> Result<()> {
    let (Some(dir), Some(installed), Some(link)) =
        (install_dir(), installed_exe(), start_menu_link())
    else {
        bail!("Windows did not give this process a folder to install into");
    };
    let source = exe_path()?;
    // The resolved folder, not `%LOCALAPPDATA%`: the lines below name places the
    // user can open in Explorer afterwards, and an environment variable is not
    // one. Running *from* that folder already is the install, so there would be
    // nothing to do and saying so beats copying the file onto itself.
    if running_installed() {
        bail!(
            "{APP_TITLE} is already installed: this is that copy, running from {}",
            installed.display()
        );
    }

    // Is another copy running from somewhere else? A dialog window exists under
    // the app's caption whatever that copy is showing (`ui_win` creates it before
    // deciding whether to display it), so this finds a tray-only copy too. The
    // install is still exactly right - the new copy just cannot start its own
    // tray item until the old one quits - so it is said, not refused.
    let other_running = !unsafe { FindWindowW(ptr::null(), wide(APP_TITLE).as_ptr()) }.is_null();

    // The folder and the binary, the only two steps that stop everything: with
    // no copy there is nothing installed to report on. The running image is
    // copied, never moved or deleted - this process is executing it, Windows
    // lets the file be read while it runs, and the file the user downloaded
    // stays where they put it.
    fs::create_dir_all(&dir)
        .with_context(|| format!("install failed: could not create {}", dir.display()))?;
    fs::copy(&source, &installed).with_context(|| {
        format!(
            "install failed: could not copy {source} to {}",
            installed.display()
        )
    })?;
    log(&format!("installed {source} as {}", installed.display()));

    // A mark left on the copy would make SmartScreen stop the first launch - and,
    // worse, the login start - so it is cleared here, once, where the user asked
    // for the install. It is not a failure: a mark that will not go is a warning
    // on the next launch, not a reason to undo a copied file.
    match unblock(&installed) {
        Ok(true) => {
            log("cleared the downloaded-file mark; Windows will not warn on the first launch")
        }
        Ok(false) => {}
        Err(e) => log(&format!(
            "the downloaded-file mark was left on {}: {e}",
            installed.display()
        )),
    }

    // What went wrong after the copy, kept to be said once at the end, after
    // everything that could still work has been reported.
    let mut problems: Vec<String> = Vec::new();
    // The login entry, naming the *installed* copy rather than this one, and
    // through the same writer the settings window's Save uses: one slot, one
    // shape of value, whatever route the user took to fill it.
    if let Err(e) = set_autostart(&installed, true) {
        problems.push(format!("the login entry was not written: {e}"));
    } else {
        log(&format!(
            "the login entry now starts the copy: {}",
            run_command_for(&installed.display().to_string())
        ));
    }
    // The Start-menu shortcut is a COM object, and COM is initialised per
    // thread: this is the one apartment this process ever needs, taken here
    // because the settings window no longer touches COM at all. `S_OK` (apartment
    // now up) and `S_FALSE` (this thread already had one) are both success, and
    // so is `RPC_E_CHANGED_MODE`: something already in this process chose a
    // different model, and the link object works in the apartment that won.
    // Anything else is logged rather than fatal - an install that prints the
    // copied file beats one that stops over a Start menu. There is no
    // `CoUninitialize`: this process exits after the last line it prints.
    unsafe {
        let apartment = CoInitializeEx(ptr::null(), COINIT_APARTMENTTHREADED as u32);
        if apartment != S_OK && apartment != S_FALSE && apartment != RPC_E_CHANGED_MODE {
            log(&format!(
                "no COM apartment on the install thread: {}",
                hresult(apartment)
            ));
        }
        match create_shortcut(&link, &installed, &dir) {
            Ok(()) => log(&format!("Start menu entry: {}", link.display())),
            Err(e) => problems.push(format!("the Start menu entry was not created: {e:#}")),
        }
    }
    if other_running {
        log(&format!(
            "another {APP_TITLE} is running from elsewhere and keeps the hotkey; the \
             installed copy takes over at the next login, or now if you quit that one \
             and start {APP_TITLE} from {}",
            installed.display()
        ));
    }
    if !problems.is_empty() {
        bail!("{}", problems.join("\n"));
    }
    Ok(())
}

/// Clear the `Zone.Identifier` stream that marks a file as downloaded, the same
/// thing Explorer's **Unblock** checkbox does. `fs::copy` carries alternate data
/// streams along with the file, so without this the installed copy still holds
/// the browser's mark and SmartScreen stops the first launch with "Windows
/// protected your PC" - for a program the user has just asked to install.
///
/// `Ok(true)` means a mark was there and is gone, `Ok(false)` that there was
/// nothing to clear (a build from source, or a reinstall over an already
/// unblocked copy). A missing stream is `DeleteFileW` answering
/// `ERROR_FILE_NOT_FOUND`, which is the success case spelt the long way.
fn unblock(path: &Path) -> io::Result<bool> {
    // `DeleteFileW` takes a stream as `file:stream`, which is the documented way
    // to remove one without touching the file itself.
    let stream = wide(&format!("{}:Zone.Identifier", path.display()));
    if unsafe { DeleteFileW(stream.as_ptr()) } != FALSE {
        return Ok(true);
    }
    match unsafe { GetLastError() } {
        ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => Ok(false),
        other => Err(io::Error::other(format!(
            "could not clear the downloaded-file mark: {}",
            win32(other)
        ))),
    }
}

/// Take the install back: the login entry and the Start-menu entry go now, the
/// file itself at the next restart because this very process is executing it.
/// The config is left alone - it lives in the roaming app-data folder, and
/// somebody removing a program is not somebody who has asked for their settings
/// to be erased with it.
pub fn uninstall() -> Result<()> {
    let (Some(installed), Some(link)) = (installed_exe(), start_menu_link()) else {
        bail!("Windows did not give this process a folder to uninstall from");
    };
    let running = exe_path()?;
    // The install is a property of the installed copy - it is the only one that
    // can schedule its own running image for deletion - so a copy downloaded
    // anywhere else has nothing here to take apart.
    if !running_installed() {
        bail!(
            "{APP_TITLE} is not running from {}, so there is nothing for this copy to \
             uninstall; run /uninstall from the installed one",
            installed.display()
        );
    }

    let mut problems: Vec<String> = Vec::new();
    // The login entry first: the one outcome worse than no entry is an entry
    // that tries to start a file the session manager is about to delete.
    match clear_autostart() {
        Ok(true) => log("the login entry was removed"),
        // Not a failure: "nothing was there" is the state that was asked for.
        Ok(false) => log("there was no login entry"),
        Err(e) => problems.push(format!("the login entry was not removed: {e}")),
    }
    // The menu entry goes now rather than on the restart, because the Start menu
    // is where a dead entry gets clicked by accident. No entry is the state that
    // was asked for, whatever reason there was not one already.
    if let Err(e) = fs::remove_file(&link) {
        if e.kind() != io::ErrorKind::NotFound {
            problems.push(format!("could not remove {}: {e}", link.display()));
        }
    } else {
        log(&format!(
            "the Start menu entry was removed from {}",
            link.display()
        ));
    }
    // The running image: `MoveFileExW` with no destination is the documented ask
    // for "delete this at the next restart", and it works without elevation because the
    // pending-operations list is read from `HKCU` as well as the machine's.
    // Asking for a reboot is the honest trade - nothing else in Windows takes a
    // file away from the process that is running it.
    let path_w = wide(&running);
    if unsafe { MoveFileExW(path_w.as_ptr(), ptr::null(), MOVEFILE_DELAY_UNTIL_REBOOT) } != FALSE {
        log(&format!("{running} will be deleted at the next restart"));
    } else {
        problems.push(format!(
            "could not schedule {running} for deletion at the next restart: {}",
            win32(unsafe { GetLastError() })
        ));
    }
    log(&format!(
        "settings kept in {}",
        config::config_dir().display()
    ));
    if !problems.is_empty() {
        bail!("{}", problems.join("\n"));
    }
    Ok(())
}

// ---- the login entry ------------------------------------------------------

/// The command MonSwitch's [`RUN_KEY`] entry holds, exactly as stored, or `None`
/// when there is no entry to read or the registry would not answer. The reason a
/// read failed goes to the log here, because both callers - the settings
/// window's checkbox and the two install commands - only have the question this
/// answers, not an error to describe with.
pub fn autostart_path() -> Option<String> {
    match read_run_value() {
        Ok(command) => command,
        Err(e) => {
            log(&format!("could not read the Run key: {e}"));
            None
        }
    }
}

/// Point MonSwitch's [`RUN_KEY`] entry at `exe`: the path in double quotes, then
/// `--tray` when `tray`. That key is parsed as a command line, so an unquoted
/// `C:\Users\Kim My\monswitch.exe` starts a program called `C:\Users\Kim` with an
/// argument, and nothing appears to happen at login; every launcher quotes it for
/// that reason. `--tray` is there because a thing that starts itself at every login
/// has no business covering the screen: the same binary double-clicked opens the
/// window, which is what clicking an icon means.
pub fn set_autostart(exe: &Path, tray: bool) -> io::Result<()> {
    let path = exe.display().to_string();
    let command = if tray {
        run_command_for(&path)
    } else {
        format!("\"{path}\"")
    };
    write_run_value(&command)
}

/// Remove MonSwitch's entry from [`RUN_KEY`]. `Ok(true)` means the entry was
/// there and is gone; `Ok(false)` means there was nothing to remove. The
/// checkbox's untick and `/uninstall` both call this.
pub fn clear_autostart() -> io::Result<bool> {
    let sub_key = wide(RUN_KEY);
    let value_name = wide(RUN_VALUE);

    // Removing opens rather than creates: removing an entry that was never
    // written must not leave an empty `Run` key behind as proof somebody asked.
    let mut key: HKEY = ptr::null_mut();
    let status =
        unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, sub_key.as_ptr(), 0, RUN_ACCESS, &mut key) };
    if status == ERROR_FILE_NOT_FOUND || status == ERROR_PATH_NOT_FOUND {
        return Ok(false); // No key, so no entry: already what was asked for.
    }
    if status != ERROR_SUCCESS {
        return Err(io::Error::other(format!(
            "could not open HKCU\\{RUN_KEY}: {}",
            win32(status)
        )));
    }
    let status = unsafe { RegDeleteValueW(key, value_name.as_ptr()) };
    unsafe { RegCloseKey(key) };
    // The same answer, one level down: "nothing to remove" is the state the
    // caller asked for, not a failure to interrupt them about.
    if status == ERROR_FILE_NOT_FOUND {
        return Ok(false);
    }
    if status != ERROR_SUCCESS {
        return Err(io::Error::other(format!(
            "could not remove HKCU\\{RUN_KEY}\\{RUN_VALUE}: {}",
            win32(status)
        )));
    }
    Ok(true)
}

/// The command the Run key holds for MonSwitch: the path in double quotes, then
/// `--tray`. The settings window compares against this exact string to decide
/// whether its checkbox is ticked, and `/install` writes it for the copy.
pub(crate) fn run_command_for(path: &str) -> String {
    format!("\"{path}\" --tray")
}

/// Write MonSwitch's [`RUN_KEY`] entry, with `command` as its value. Taking the
/// whole command line is what lets the login entry name a binary that is not
/// this one: the checkbox passes the running exe, `/install` passes the copy.
fn write_run_value(command: &str) -> io::Result<()> {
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
        return Err(io::Error::other(format!(
            "could not open HKCU\\{RUN_KEY}: {}",
            win32(status)
        )));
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
        return Err(io::Error::other(format!(
            "could not write HKCU\\{RUN_KEY}\\{RUN_VALUE}: {}",
            win32(status)
        )));
    }
    Ok(())
}

/// MonSwitch's raw Run value, or `None` when there is no entry to read. The
/// buffer grows while the registry says it is too small: the command is a path
/// the user chose, so no fixed size is safe.
fn read_run_value() -> io::Result<Option<String>> {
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
                buf.as_mut_ptr().cast::<std::ffi::c_void>(),
                &mut bytes,
            )
        };
        if status == ERROR_MORE_DATA {
            if units > 32_768 {
                return Err(io::Error::other("the Run entry is too long to read"));
            }
            units *= 2;
            continue;
        }
        if status == ERROR_FILE_NOT_FOUND || status == ERROR_PATH_NOT_FOUND {
            return Ok(None);
        }
        if status != ERROR_SUCCESS {
            return Err(io::Error::other(format!(
                "could not read HKCU\\{RUN_KEY}\\{RUN_VALUE}: {}",
                win32(status)
            )));
        }
        // `bytes` counts what was written including the stored terminator, so the
        // text is everything before it; `trim_end_matches` drops it whatever the
        // registry decided to report.
        let len = ((bytes as usize) / mem::size_of::<u16>()).min(units);
        let text = String::from_utf16_lossy(&buf[..len]);
        return Ok(Some(text.trim_end_matches('\0').to_string()));
    }
}

// ---- where the install lives ----------------------------------------------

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

/// Is the running binary the installed one? The install refuses when it is (it
/// is already done) and the uninstall refuses when it is not (a copy elsewhere
/// has no install of its own to remove). The comparison is the one Windows
/// makes: paths differing only in case are the same path. The folder's case is
/// not incidental either - the README has always spelled it `monswitch` and the
/// install writes `MonSwitch`.
fn running_installed() -> bool {
    let (Some(installed), Ok(running)) = (installed_exe(), exe_path()) else {
        return false;
    };
    running.eq_ignore_ascii_case(&installed.display().to_string())
}

/// This executable's own path: what the checkbox names, what `/install` copies,
/// and what `/uninstall` schedules for deletion.
///
/// `GetModuleFileNameW` reports a full buffer by returning its size, and on recent
/// Windows may return a length larger than the buffer it was given, so the length
/// is clamped to what was actually written and the buffer grows until it fits.
pub(crate) fn exe_path() -> Result<String> {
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

// ---- the Start-menu shortcut ------------------------------------------------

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
        this: *mut std::ffi::c_void,
        iid: *const GUID,
        out: *mut *mut std::ffi::c_void,
    ) -> HRESULT,
    add_ref: unsafe extern "system" fn(this: *mut std::ffi::c_void) -> u32,
    release: unsafe extern "system" fn(this: *mut std::ffi::c_void) -> u32,
    get_path: usize,
    get_idlist: usize,
    set_idlist: usize,
    get_description: usize,
    set_description:
        unsafe extern "system" fn(this: *mut std::ffi::c_void, text: PCWSTR) -> HRESULT,
    get_working_directory: usize,
    set_working_directory:
        unsafe extern "system" fn(this: *mut std::ffi::c_void, dir: PCWSTR) -> HRESULT,
    get_arguments: usize,
    set_arguments: unsafe extern "system" fn(this: *mut std::ffi::c_void, args: PCWSTR) -> HRESULT,
    get_hotkey: usize,
    set_hotkey: usize,
    get_show_cmd: usize,
    set_show_cmd: usize,
    get_icon_location: usize,
    set_icon_location: usize,
    set_relative_path: usize,
    resolve: usize,
    set_path: unsafe extern "system" fn(this: *mut std::ffi::c_void, path: PCWSTR) -> HRESULT,
}

/// `IPersistFile`'s vtable: `IUnknown`, then the one method of `IPersist`, then its
/// own five in declaration order (`IsDirty`, `Load`, `Save`, `SaveCompleted`,
/// `GetCurFile`).
#[repr(C)]
#[allow(dead_code)]
struct PersistFileVtbl {
    query_interface: unsafe extern "system" fn(
        this: *mut std::ffi::c_void,
        iid: *const GUID,
        out: *mut *mut std::ffi::c_void,
    ) -> HRESULT,
    add_ref: unsafe extern "system" fn(this: *mut std::ffi::c_void) -> u32,
    release: unsafe extern "system" fn(this: *mut std::ffi::c_void) -> u32,
    get_class_id: usize,
    is_dirty: usize,
    load: usize,
    save: unsafe extern "system" fn(
        this: *mut std::ffi::c_void,
        file: PCWSTR,
        remember: BOOL,
    ) -> HRESULT,
    save_completed: usize,
    get_cur_file: usize,
}

/// Put a Start-menu entry for `target` at `link`, the way Explorer makes one: the
/// shell's own link object, its fields filled, the file written through
/// `IPersistFile`. Doing it by hand instead (the `.lnk` format is a shell item list)
/// is how a shortcut ends up pointing at nothing after a Windows update.
///
/// `unsafe` because it talks to COM, which needs the apartment `install()` asked
/// for on this thread. The object is created, used and released here and never
/// escapes.
unsafe fn create_shortcut(link: &Path, target: &Path, working_dir: &Path) -> Result<()> {
    let mut object: *mut std::ffi::c_void = ptr::null_mut();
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
    // caller: a half-filled link object must not outlive the call that failed.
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
    object: *mut std::ffi::c_void,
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
    let mut file: *mut std::ffi::c_void = ptr::null_mut();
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

/// Turn a failing `HRESULT` into the sentence the console needs: which call,
/// which number. See [`win32`] for why the number is printed and not translated.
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

/// A `WIN32_ERROR` in a form the user can quote. The registry calls return these
/// directly, and an error line is a poor place for a sentence the user cannot do
/// anything with, so the number beats a `FormatMessageW` call and whatever second
/// line it would bring with it.
fn win32(status: WIN32_ERROR) -> String {
    format!("Windows error {status}")
}
