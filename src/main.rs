// monswitch: press a global hotkey, the monitor switches to the other computer.
//
// Run the same binary on both machines. Each machine's config names the input
// to switch TO, so the hotkey always means "go to the other one". Because the
// keyboard lives on the monitor's USB hub, whichever machine is on screen is
// the one that receives the hotkey and sends the DDC/CI command.

#![cfg_attr(windows, windows_subsystem = "windows")]

mod ddc;
mod hotkey;
// The per-user Windows installer: `/install` and `/uninstall` in the argument
// match below. It shares the Run-key helpers with `ui_win`'s autostart checkbox,
// and it is not built for any other target.
#[cfg(windows)]
mod install;
// Each platform's settings UI is its own windowing API: Win32 in `ui_win`,
// AppKit in `ui_mac`. Both own the process for as long as they run, and neither
// is built for the other's target.
#[cfg(target_os = "macos")]
mod ui_mac;
#[cfg(windows)]
mod ui_win;

use anyhow::{Context, Result, anyhow, bail};
use ddc_hi::{Ddc, Display};
use monswitch::config::{self, Config};
use monswitch::vesa;
use std::{fs, io::Write};

/// One line of the log: stdout, then the config directory's `monswitch.log`, then
/// the same file name under the system's temp directory.
///
/// The tray app has no console and opens no window of its own, so this file is the
/// only place a failure still exists afterwards, and failures are why anyone reads
/// it: a hotkey another app already holds, a panel that stopped answering. A config
/// directory that cannot be written - read-only, full, one whose parent the OS has
/// not made yet - must not be able to take the record with it, so the temp directory
/// is the fallback and the line says it landed there. Both failing ends it: there is
/// nowhere left to say so, and a logging call that returns an error is a crash in the
/// middle of a switch nobody asked for.
fn log(msg: &str) {
    println!("{msg}");
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let line = format!("[{ts}] {msg}");
    let dir = config::config_dir();
    let _ = fs::create_dir_all(&dir);
    if append_log(&dir.join("monswitch.log"), &line).is_ok() {
        return;
    }
    // Naming the directory that refused it is the useful half: the symptom is a log
    // file that never appears, and this is the only place that says why.
    let fallback = std::env::temp_dir().join("monswitch.log");
    let _ = append_log(
        &fallback,
        &format!("{line} (logged here because {} refused it)", dir.display()),
    );
}

/// Append one line, creating the file when it is missing. The caller decides what a
/// failure means, so nothing here prints or retries.
fn append_log(path: &std::path::Path, line: &str) -> std::io::Result<()> {
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    writeln!(file, "{line}")
}

/// The config, or the message the CLI prints when there is nothing usable yet.
/// Reading and validating live in `monswitch::config`; writing the template on
/// a first run is a CLI-only decision, so it stays here.
fn load_config() -> Result<Config> {
    match config::load_status() {
        config::LoadStatus::Missing(path) => {
            if let Some(dir) = path.parent() {
                fs::create_dir_all(dir)?;
            }
            fs::write(&path, config::template())
                .with_context(|| format!("writing {}", path.display()))?;
            bail!(
                "No config found. Wrote a template to {} — set target_input, then run again.",
                path.display()
            );
        }
        // The serde message already names the unknown or bad key.
        config::LoadStatus::Invalid(path, msg) => {
            bail!("parsing {}: {msg}", path.display());
        }
        config::LoadStatus::Ok(cfg) => {
            if cfg.target_input == 0 {
                bail!(
                    "target_input is 0 in {} — set it to the other computer's input value.",
                    config::config_path().display()
                );
            }
            Ok(cfg)
        }
    }
}

fn parse_num(s: &str) -> Result<u16> {
    let s = s.trim();
    let v = match s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        Some(hex) => u16::from_str_radix(hex, 16)?,
        None => s.parse()?,
    };
    Ok(v)
}

/// Every panel on the desk and what identifies it.
///
/// The `caps model:` at the end of each entry's line and the input list under it
/// are what tell two panels apart: on Windows `ddc-hi`'s WinAPI backend reads no
/// EDID, so every panel has the same id, no manufacturer and no model, and without
/// them a two-monitor desk prints two identical entries and the user has no way to
/// know which one `monswitch set` is talking to.
fn cmd_list() -> Result<()> {
    let mut displays = Display::enumerate();
    if displays.is_empty() {
        println!("No DDC/CI-capable monitors found.");
    }
    for (n, d) in displays.iter_mut().enumerate() {
        let panel = ddc::read_panel(d);
        println!(
            "[{n}] {}",
            ddc::describe(d, panel.as_ref().and_then(|p| p.model.as_deref()))
        );
        match panel.as_ref() {
            None => println!("     caps: read failed"),
            Some(panel) if panel.values.is_empty() => println!("     inputs: none"),
            Some(panel) => {
                let listed: Vec<String> = panel
                    .values
                    .iter()
                    .map(|v| vesa::describe(*v as u16))
                    .collect();
                println!("     inputs: {}", listed.join(", "));
            }
        }
        match d.handle.get_vcp_feature(ddc::INPUT_SELECT) {
            Ok(v) => println!(
                "     input select (VCP 0x60): current = 0x{:02X} ({})   raw sh=0x{:02X} sl=0x{:02X}",
                v.value(),
                v.value(),
                v.sh,
                v.sl
            ),
            Err(e) => println!("     input select (VCP 0x60): read failed: {e}"),
        }
    }
    Ok(())
}

fn usage() {
    println!(
        "monswitch — switch monitor input over DDC/CI with a global hotkey

USAGE:
  monswitch            run the tray app and open its window
  monswitch --tray     run it hidden in the tray; this is what start-at-login uses
  monswitch run        the same as --tray, spelled the way it always was
  monswitch list       show monitors and their current input value
  monswitch set <n>    switch input now (decimal or 0x hex), e.g. monswitch set 0x0F
  monswitch switch     do what the hotkey does, once
  monswitch config     print the config file path
  monswitch caps       dump each monitor's capability string (diagnostic)
  MonSwitch.exe /install   install for this user and start it at login; /uninstall reverses it

config: {}",
        config::config_path().display()
    );
}

/// The background app: the tray icon and the hotkey, which is a different toolkit
/// on each platform (the Windows dialog in `ui_win`, the macOS window and menu bar
/// item in `ui_mac`). The CLI subcommands never start one.
///
/// `hidden` decides only whether the window opens when the app does: a
/// double-clicked icon shows it, a login start does not. A setup the app cannot
/// run without - no config, an unparsable one, `target_input = 0`, a hotkey another
/// app owns - opens the window whatever was asked, because that is the fix.
fn tray_app(hidden: bool) -> Result<()> {
    #[cfg(windows)]
    {
        ui_win::run(hidden)
    }
    #[cfg(target_os = "macos")]
    {
        ui_mac::run(hidden)
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = hidden;
        // No UI is built for a third platform, and `ddc-hi` has no backend here
        // either, so this is a polite refusal rather than a compile error waiting
        // to happen.
        bail!("no background mode on this platform: use `monswitch set <n>`")
    }
}

fn main() {
    #[cfg(windows)]
    unsafe {
        // GUI-subsystem binary: borrow the terminal we were launched from, if any,
        // so `monswitch list` etc. can print.
        use windows_sys::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};
        AttachConsole(ATTACH_PARENT_PROCESS);
    }

    let args: Vec<String> = std::env::args().skip(1).collect();

    // The installer is a flag, not a button: `/install` copies this exe to
    // `%LOCALAPPDATA%\Programs\MonSwitch` and points the login entry and the
    // Start menu at the copy; `/uninstall` takes that back. Windows has always
    // spelt its switches with a slash and ignores their case, so both spellings
    // are taken and the comparison ignores case. Everything the two do prints
    // as it goes; a failure ends the command non-zero, logged like every other.
    #[cfg(windows)]
    {
        let flag = args.first().map(|a| a.to_ascii_lowercase());
        let finished = match flag.as_deref() {
            Some("/install") | Some("--install") => Some(install::install()),
            Some("/uninstall") | Some("--uninstall") => Some(install::uninstall()),
            _ => None,
        };
        if let Some(result) = finished {
            if let Err(e) = result {
                log(&format!("error: {e:#}"));
                std::process::exit(1);
            }
            std::process::exit(0);
        }
    }

    let result = match args.first().map(String::as_str) {
        // No argument is the double-click: the window comes up. `--tray` is what
        // the app itself writes into the login entry, and `run` has always meant
        // the same thing, so both start in the tray with nothing on screen.
        None => tray_app(false),
        Some("run") | Some("--tray") => tray_app(true),
        Some("list") => cmd_list(),
        Some("set") => args
            .get(1)
            .ok_or_else(|| anyhow!("usage: monswitch set <value>"))
            .and_then(|s| parse_num(s))
            .and_then(|v| {
                let pattern = load_config().ok().and_then(|c| c.monitor);
                // The lock covers the pick and the write as one transaction:
                // `find_monitor` may probe every panel's capability string, and
                // the handle it chose is the one written through. See
                // `ddc::with_ddc` for what that keeps off a panel's wire.
                ddc::with_ddc(|| {
                    let (mut mon, panel) = ddc::find_monitor(pattern.as_deref())?;
                    mon.handle.set_vcp_feature(ddc::INPUT_SELECT, v)?;
                    println!(
                        "input set to 0x{v:02X} on {}",
                        ddc::describe(&mon, panel.model.as_deref())
                    );
                    Ok(())
                })
            }),
        // `apply` answers with the panel it wrote to. The CLI's report is its exit
        // status, and `monswitch list` is where the panel names are read, so the
        // value is dropped here rather than printed on a stdout a script parses.
        Some("switch") => load_config().and_then(|c| ddc::apply(&c).map(|_| ())),
        Some("caps") => ddc::caps_report(),
        Some("config") => {
            println!("{}", config::config_path().display());
            Ok(())
        }
        Some(_) => {
            usage();
            Ok(())
        }
    };
    if let Err(e) = result {
        log(&format!("error: {e:#}"));
        std::process::exit(1);
    }
    // Leave here rather than falling off the end of `main`. Every answer this
    // program gives has already been printed and logged by now, and running
    // destructors on the way out means closing the DDC handles, which on Windows
    // waits for the display driver: long enough that `monswitch set 26` printed its
    // line and then looked hung. A one-shot command is finished when it has said
    // its piece, and the tray path is finished too - `ui_win::run` and `ui_mac::run`
    // only return once the user has quit, and the OS takes the icon and the hotkey
    // registration back with the process.
    std::process::exit(0);
}
