# monswitch

One global hotkey that switches the monitor to the other computer, sent over DDC/CI.
The same code builds on Windows and macOS (Apple Silicon).

Each machine's config holds the input value of the *other* machine, so pressing the
hotkey always means "switch to the other computer". Because the keyboard is plugged into
the monitor's USB hub, the computer currently on screen is the one that gets the hotkey.

## Building it yourself

Needs Rust (https://rustup.rs). On Windows you also need the MSVC build tools; on macOS, the Xcode command line tools.

```
cargo build --release
```

The binary ends up at `target/release/monswitch` (or `monswitch.exe` on Windows).
CI builds wrap it in `Monswitch.app` (that is where macOS takes the icon from); a local `cargo build` gives you just the binary.

Prebuilt macOS (Apple Silicon) binaries come from the `build:macos` job in the
GitLab pipeline: push a `v*` tag, or run a pipeline from the web UI, then
download the `Monswitch.app` artifact from the pipeline page. The Windows
`monswitch.exe` is cross-compiled by the `build:windows` job on the shared
Docker runner (mingw-w64, no Windows machine involved).

A bundle downloaded from CI is quarantined by Gatekeeper; clear the flag before
first launch with `xattr -dr com.apple.quarantine /Applications/Monswitch.app`
(or right-click → Open).

## Commands

| Command | What it does |
|---|---|
| `monswitch` | Opens the tray app; press the hotkey to switch |
| `monswitch list` | Lists the monitors it can see and the current Input Select (VCP 0x60) value |
| `monswitch set 0x0F` | Switches the input right away (good for testing values) |
| `monswitch switch` | Does exactly what the hotkey does, once |
| `monswitch config` | Prints the config file path |

The first time it runs, it writes a config template here:

- Windows: `%APPDATA%\monswitch\config.toml`
- macOS: `~/Library/Application Support/monswitch/config.toml`

Logs are written to `monswitch.log` in the same folder.

## Settings

`monswitch` starts in the tray (Windows) or the menu bar (macOS) and stays there, so the
hotkey keeps working with no window open. The tray menu has **Settings…**, **Switch now**
and **Quit**; closing the window only hides it. Launching it a second time raises the
window of the copy that is already running instead of competing for the hotkey.

The window is the whole configuration; the config file is just where it is stored.

- **Monitor** — only shown when more than one DDC-capable display is present. Picking one
  stores a short unique part of its model name.
- **Current input** — read live from VCP 0x60. It is information, not a setting.
- **Target input** — the inputs the monitor says it has, as plain VCP numbers (`15`, `17`,
  `18`, `26`). If the monitor does not publish that list, or the read is truncated, the field
  is editable: type the number (decimal or `0x`) the OSD or ControlMyMonitor shows for the
  port. `0` means unset and is never offered.
- **Hotkey** — click the field and press the combination you want. Esc cancels. The old
  hotkey is released while the field has focus, so pressing the old combo does not switch
  the monitor mid-capture. A combination another app already owns is refused, and the
  previous one keeps working.
- **Save** writes the config file and re-registers the hotkey. **Reset** rewrites the
  shipped template after asking, which is the way out of a config file that no longer
  parses.

Startup problems — a missing or unparseable config, target input `0`, a hotkey another app
owns — open the window with the reason in the status line instead of exiting silently.

## Config

The window writes this file for you; edit it by hand only for things the window does not
show. `monswitch config` prints the file in use: when the normal per-user location refuses
a write — macOS `Application Support` can, after a home directory restore — the app falls
back to `~/.config/monswitch/config.toml`, and to the temp directory as a last resort.

```toml
hotkey = "ctrl+alt+shift+KeyM"   # same physical keys on both machines
target_input = 0x1B              # the OTHER machine's input value
monitor = "PG32UCWM"
delay_ms = 0                 # raise to ~150 only if the keys go to the wrong host

# only needed if the keyboard/mouse don't follow the input change
# [[pre_writes]]
# code = 0xE7
# value = 0x01
```

Windows may warn about `monswitch.exe` the first time — it is unsigned and new, which is
what SmartScreen reacts to. Allow it once, or sign the binary.

## Start at login

Tick **Start with Windows** / **Start at login** in the window and Save. That is the whole
setup: on Windows it writes `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\monswitch`
with the quoted path of the running exe, on macOS it writes and enables
`~/Library/LaunchAgents/io.dotslash.monswitch.plist`. Untick and Save to remove it.

Both of those point at **where the executable is at the time you tick the box**, so keep it
somewhere permanent first (`%LOCALAPPDATA%\Programs\monswitch\` on Windows,
`/Applications/Monswitch.app` on macOS). Move the file afterwards and the entry points at
nothing; retick it from the new location.

Minimising the window (or closing it) leaves the app in the tray / menu bar. **Quit** in
that menu is the only thing that stops it.

## Manual checklist

Run this on each machine after installing a build; nothing in CI can click a control.

1. Start it with no config: the window opens, says there is no config, and Save refuses
   until a target input is picked.
2. Pick the other machine's input, press a hotkey, Save. The hotkey works immediately and
   after a relaunch.
3. Close the window: the tray/menu-bar item stays, the hotkey still works. **Quit** exits.
4. Launch it again while running: the existing window comes up, no second tray icon, no
   "hotkey taken" error.
5. Unplug the monitor or let it sleep, press the hotkey: the status line says the write
   failed, the app keeps running, and the hotkey works when the monitor is back.
6. Put a different app on the hotkey you want: Save reports it and the previous combo keeps
   working.
7. Break the config by hand (`bogus = 1`), restart: the window names the key, Reset rewrites
   the template, Save works again.
8. Focus the hotkey field and press the live combo: the monitor must not switch; Esc puts
   the old combo back.

## Platform behaviour you should know
