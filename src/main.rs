// monswitch: press a global hotkey, the monitor switches to the other computer.
//
// Run the same binary on both machines. Each machine's config names the input
// to switch TO, so the hotkey always means "go to the other one". Because the
// keyboard lives on the monitor's USB hub, whichever machine is on screen is
// the one that receives the hotkey and sends the DDC/CI command.

#![cfg_attr(windows, windows_subsystem = "windows")]

use anyhow::{Context, Result, anyhow, bail};
use ddc_hi::{Ddc, Display};
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState, hotkey::HotKey};
use serde::Deserialize;
use std::{
    fs,
    io::Write,
    path::PathBuf,
    str::FromStr,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::Duration,
};
use tao::event_loop::{ControlFlow, EventLoopBuilder};

/// MCCS VCP code for "Input Select".
const INPUT_SELECT: u8 = 0x60;

const TEMPLATE: &str = r#"# monswitch config
#
# Key combo that switches the monitor away from THIS computer.
# Modifiers: ctrl, alt (option on Mac), shift, super (Win / Cmd).
# Keys use W3C names: KeyA..KeyZ, Digit0..Digit9, F1..F24, Backquote, ...
hotkey = "ctrl+alt+shift+KeyM"

# Input Select (VCP 0x60) value of the OTHER computer's input.
# Find it with `monswitch list` while the other computer is on screen,
# or use the number you already tested in ControlMyMonitor.
target_input = 0x00

# Substring matched against the monitor's name/ID. If nothing matches and
# only one DDC-capable monitor is found, that monitor is used.
monitor = "PG32UCWM"

# Wait this long after the hotkey is released before switching, so the
# keys are fully up before the keyboard moves to the other computer.
delay_ms = 150

# Optional extra VCP writes sent BEFORE the input change, e.g. a vendor code
# that moves the monitor's USB/KVM upstream if it doesn't follow the input.
# [[pre_writes]]
# code = 0xE7
# value = 0x01
"#;

#[derive(Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
struct Config {
    hotkey: String,
    target_input: u16,
    #[serde(default)]
    monitor: Option<String>,
    #[serde(default = "default_delay")]
    delay_ms: u64,
    #[serde(default)]
    pre_writes: Vec<VcpWrite>,
}

#[derive(Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
struct VcpWrite {
    code: u8,
    value: u16,
}

fn default_delay() -> u64 {
    150
}

fn config_dir() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("monswitch")
}

fn config_path() -> PathBuf {
    std::env::var_os("MONSWITCH_CONFIG")
        .map(PathBuf::from)
        .unwrap_or_else(|| config_dir().join("config.toml"))
}

fn log(msg: &str) {
    println!("{msg}");
    let dir = config_dir();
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

fn load_config() -> Result<Config> {
    let path = config_path();
    if !path.exists() {
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(&path, TEMPLATE)?;
        bail!(
            "No config found. Wrote a template to {} — set target_input, then run again.",
            path.display()
        );
    }
    let text = fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    let cfg: Config = toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    if cfg.target_input == 0 {
        bail!("target_input is 0 in {} — set it to the other computer's input value.", path.display());
    }
    Ok(cfg)
}

fn describe(d: &Display) -> String {
    let i = &d.info;
    format!(
        "{} | id: {} | mfr: {} | model: {}",
        i.backend,
        i.id,
        i.manufacturer_id.as_deref().unwrap_or("?"),
        i.model_name.as_deref().unwrap_or("?"),
    )
}

/// Pick the monitor to talk to: substring match first, else the only one present.
fn find_monitor(pattern: Option<&str>) -> Result<Display> {
    let mut displays = Display::enumerate();
    if displays.is_empty() {
        bail!("no DDC/CI-capable monitors found (is DDC/CI enabled in the monitor's OSD?)");
    }
    if let Some(p) = pattern.map(str::to_lowercase) {
        if let Some(idx) = displays.iter().position(|d| {
            let i = &d.info;
            [Some(&i.id), i.model_name.as_ref(), i.manufacturer_id.as_ref()]
                .into_iter()
                .flatten()
                .any(|s| s.to_lowercase().contains(&p))
        }) {
            return Ok(displays.swap_remove(idx));
        }
    }
    if displays.len() == 1 {
        return Ok(displays.remove(0));
    }
    let list: Vec<String> = displays.iter().map(describe).collect();
    Err(anyhow!(
        "several monitors found and none matched {:?}:\n  {}",
        pattern,
        list.join("\n  ")
    ))
}

fn switch(cfg: &Config) -> Result<()> {
    let mut mon = find_monitor(cfg.monitor.as_deref())?;
    for w in &cfg.pre_writes {
        mon.handle
            .set_vcp_feature(w.code, w.value)
            .with_context(|| format!("writing VCP 0x{:02X} = 0x{:X}", w.code, w.value))?;
        thread::sleep(Duration::from_millis(50));
    }
    mon.handle
        .set_vcp_feature(INPUT_SELECT, cfg.target_input)
        .with_context(|| format!("setting input to 0x{:X}", cfg.target_input))?;
    Ok(())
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
        println!("[{n}] {}", describe(&d));
        match d.handle.get_vcp_feature(INPUT_SELECT) {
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

fn cmd_run() -> Result<()> {
    let cfg = load_config()?;
    let hotkey = HotKey::from_str(&cfg.hotkey)
        .map_err(|e| anyhow!("bad hotkey {:?}: {e}", cfg.hotkey))?;

    #[allow(unused_mut)]
    let mut event_loop = EventLoopBuilder::new().build();
    #[cfg(target_os = "macos")]
    {
        // Background app: no Dock icon, no menu bar.
        use tao::platform::macos::{ActivationPolicy, EventLoopExtMacOS};
        event_loop.set_activation_policy(ActivationPolicy::Accessory);
    }

    let manager = GlobalHotKeyManager::new().map_err(|e| anyhow!("hotkey manager: {e}"))?;
    manager
        .register(hotkey)
        .map_err(|e| anyhow!("could not register {:?} (already taken by another app?): {e}", cfg.hotkey))?;

    let id = hotkey.id();
    static BUSY: AtomicBool = AtomicBool::new(false);
    GlobalHotKeyEvent::set_event_handler(Some(move |ev: GlobalHotKeyEvent| {
        // Fire on release so the keys are up before the keyboard changes hosts.
        if ev.id != id || ev.state != HotKeyState::Released {
            return;
        }
        if BUSY.swap(true, Ordering::SeqCst) {
            return;
        }
        let cfg = cfg.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(cfg.delay_ms));
            match switch(&cfg) {
                Ok(()) => log(&format!("switched input to 0x{:X}", cfg.target_input)),
                Err(e) => log(&format!("switch failed: {e:#}")),
            }
            // Ignore stray repeats while the monitor re-syncs.
            thread::sleep(Duration::from_millis(1000));
            BUSY.store(false, Ordering::SeqCst);
        });
    }));

    log(&format!("monswitch running; hotkey = {}", hotkey.into_string()));
    event_loop.run(move |_event, _, control_flow| {
        let _keep_alive = &manager;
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
        config_path().display()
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
        None | Some("run") => cmd_run(),
        Some("list") => cmd_list(),
        Some("set") => args
            .get(1)
            .ok_or_else(|| anyhow!("usage: monswitch set <value>"))
            .and_then(|s| parse_num(s))
            .and_then(|v| {
                let pattern = load_config().ok().and_then(|c| c.monitor);
                let mut mon = find_monitor(pattern.as_deref())?;
                mon.handle.set_vcp_feature(INPUT_SELECT, v)?;
                println!("input set to 0x{v:02X} on {}", describe(&mon));
                Ok(())
            }),
        Some("switch") => load_config().and_then(|c| switch(&c)),
        Some("config") => {
            println!("{}", config_path().display());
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
