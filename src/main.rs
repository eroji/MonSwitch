// monswitch: press a global hotkey, the monitor switches to the other computer.
//
// Run the same binary on both machines. Each machine's config names the input
// to switch TO, so the hotkey always means "go to the other one". Because the
// keyboard lives on the monitor's USB hub, whichever machine is on screen is
// the one that receives the hotkey and sends the DDC/CI command.

#![cfg_attr(windows, windows_subsystem = "windows")]

mod ddc;
mod hotkey;
#[cfg(windows)]
mod ui_win;

use anyhow::{Context, Result, anyhow, bail};
use ddc_hi::{Ddc, Display};
use monswitch::config::{self, Config};
use std::{fs, io::Write};
// Only the macOS run mode needs the event loop now: Windows has a native dialog
// and its own message pump in `ui_win`.
#[cfg(target_os = "macos")]
use tao::event_loop::{ControlFlow, EventLoopBuilder};

fn log(msg: &str) {
    println!("{msg}");
    let dir = config::config_dir();
    let _ = fs::create_dir_all(&dir);
    if let Ok(mut f) = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("monswitch.log"))
    {
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let _ = writeln!(f, "[{ts}] {msg}");
    }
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

fn cmd_list() -> Result<()> {
    let displays = Display::enumerate();
    if displays.is_empty() {
        println!("No DDC/CI-capable monitors found.");
    }
    for (n, mut d) in displays.into_iter().enumerate() {
        println!("[{n}] {}", ddc::describe(&d));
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

/// The headless tao loop, macOS-only from here on: Windows runs the tray dialog
/// in `ui_win`, which replaces this path entirely rather than sitting beside it.
#[cfg(target_os = "macos")]
fn cmd_run() -> Result<()> {
    let cfg = load_config()?;

    #[allow(unused_mut)]
    let mut event_loop = EventLoopBuilder::new().build();
    {
        // Background app: no Dock icon, no menu bar.
        use tao::platform::macos::{ActivationPolicy, EventLoopExtMacOS};
        event_loop.set_activation_policy(ActivationPolicy::Accessory);
    }

    // Registered on the event loop's thread before the loop starts: both
    // platforms deliver hotkey events to the thread that took the registration.
    let mut hotkeys = hotkey::HotkeyController::new()?;
    hotkeys.apply(&cfg.hotkey)?;

    log(&format!("monswitch running; hotkey = {}", cfg.hotkey));
    event_loop.run(move |_event, _, control_flow| {
        let _keep_alive = &hotkeys;
        *control_flow = ControlFlow::Wait;
    })
}

fn usage() {
    println!(
        "monswitch — switch monitor input over DDC/CI with a global hotkey

USAGE:
  monswitch            run in the background and listen for the hotkey
  monswitch list       show monitors and their current input value
  monswitch set <n>    switch input now (decimal or 0x hex), e.g. monswitch set 0x0F
  monswitch switch     do what the hotkey does, once
  monswitch config     print the config file path

config: {}",
        config::config_path().display()
    );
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
    let result = match args.first().map(String::as_str) {
        None | Some("run") => {
            // Windows: the tray app with its settings dialog. The CLI
            // subcommands below never start a UI.
            #[cfg(windows)]
            {
                ui_win::run()
            }
            #[cfg(not(windows))]
            {
                cmd_run()
            }
        }
        Some("list") => cmd_list(),
        Some("set") => args
            .get(1)
            .ok_or_else(|| anyhow!("usage: monswitch set <value>"))
            .and_then(|s| parse_num(s))
            .and_then(|v| {
                let pattern = load_config().ok().and_then(|c| c.monitor);
                let mut mon = ddc::find_monitor(pattern.as_deref())?;
                mon.handle.set_vcp_feature(ddc::INPUT_SELECT, v)?;
                println!("input set to 0x{v:02X} on {}", ddc::describe(&mon));
                Ok(())
            }),
        Some("switch") => load_config().and_then(|c| ddc::apply(&c)),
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
}
