# MonSwitch

One global hotkey that switches the monitor to the other computer, sent over DDC/CI.
The same code builds on Windows and macOS (Apple Silicon). The app is MonSwitch; the
binary inside it is still called `monswitch`.

Each machine's config holds the input value of the *other* machine, so pressing the
hotkey always means "switch to the other computer". Because the keyboard is plugged into
the monitor's USB hub, the computer currently on screen is the one that gets the hotkey.

## Download

Every `v*` tag publishes a GitHub Release with both platforms on it: the Windows
`MonSwitch.exe` and the macOS (Apple Silicon) `MonSwitch.app`, built by the GitLab pipeline.
Windows warns on the first run because the binaries are unsigned (SmartScreen: "More info"
then "Run anyway").
macOS needs the quarantine flag cleared after unzipping:
`xattr -dr com.apple.quarantine MonSwitch.app`.

## Building it yourself

Needs Rust (https://rustup.rs). On Windows you also need the MSVC build tools; on macOS, the Xcode command line tools.

```
cargo build --release
```

The binary ends up at `target/release/monswitch` (CI ships it as `MonSwitch.exe` on
Windows and `MonSwitch.app` on macOS).
CI builds wrap it in `MonSwitch.app` (that is where macOS takes the icon from); a local `cargo build` gives you just the binary.

Prebuilt macOS (Apple Silicon) binaries come from the `build:macos` job in the
GitLab pipeline: push a `v*` tag, or run a pipeline from the web UI, then
download the `MonSwitch.app` artifact from the pipeline page. The Windows
`MonSwitch.exe` is cross-compiled by the `build:windows` job on the shared
Docker runner (mingw-w64, no Windows machine involved).

A bundle downloaded from CI is quarantined by Gatekeeper; clear the flag before
first launch with `xattr -dr com.apple.quarantine /Applications/MonSwitch.app`
(or right-click → Open).

## Commands

| Command | What it does |
|---|---|
| `monswitch` | Runs the tray app and opens its window; press the hotkey to switch |
| `monswitch --tray` | Runs it hidden in the tray — what start-at-login uses |
| `monswitch run` | Same as `--tray`, spelled the way it always was |
| `monswitch list` | Lists the monitors it can see and the current Input Select (VCP 0x60) value |
| `monswitch set 0x0F` | Switches the input right away (good for testing values) |
| `monswitch switch` | Does exactly what the hotkey does, once |
| `monswitch config` | Prints the config file path |
| `monswitch caps` | Dumps each monitor's capability string and how long the read took — for diagnosing a panel that will not list its inputs |
| `MonSwitch.exe /install` | Windows only: copies the exe to `%LOCALAPPDATA%\Programs\MonSwitch`, points the login entry at it and adds a Start-menu entry; `/uninstall` reverses it |

The first time it runs, it writes a config template here:

- Windows: `%APPDATA%\monswitch\config.toml`
- macOS: `~/Library/Application Support/monswitch/config.toml`

Logs are written to `monswitch.log` in the same folder.

## Settings

Started with no argument, `monswitch` opens its window; `--tray` starts it in the tray
(Windows) or the menu bar (macOS) with nothing on screen, which is what the login entry
uses. Either way the item stays there for the whole run, so the hotkey keeps working with
no window open. Its menu has **Settings…**, **Switch now** and **Quit**. **Esc** puts the
window away, and on Windows so does the minimise button — which explains itself once with
a tray notification. The **X** asks *Quit MonSwitch?* and then ends the app; **Quit** in
that menu ends it without asking. Launching a second time raises the window of the copy
that is already running instead of competing for the hotkey.

The window is the whole configuration; the config file is just where it is stored. It has
no status text: while a monitor is being read, the control that waits for it says
`reading…` in place of its list and `could not read` when the read fails, and everything
else that can go wrong is a dialog.

- **Monitor** — the panels that answer DDC/CI. Picking one stores a short unique part of
  its model name.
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
owns — open the window and name the reason in a dialog instead of exiting silently.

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

Windows may warn about `MonSwitch.exe` the first time — it is unsigned and new, which is
what SmartScreen reacts to. Allow it once, or sign the binary.

## Start at login

Tick **Start with Windows** / **Start at login** in the window and Save. That is the whole
setup: on Windows it writes `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\monswitch`
with the quoted path of the running exe and `--tray` after it, on macOS it writes and
enables `~/Library/LaunchAgents/io.dotslash.monswitch.plist`, whose `ProgramArguments` are
the binary and `--tray`. Untick and Save to remove either. The flag is why a login does not
put a window in front of you; double-clicking the app still opens one.

Both of those point at **where the executable is at the time you tick the box**, so keep it
somewhere permanent first (`%LOCALAPPDATA%\Programs\MonSwitch\` on Windows,
`/Applications/MonSwitch.app` on macOS). Move the file afterwards and the entry points at
nothing; retick it from the new location. On Windows `MonSwitch.exe /install` does that move
for you (below).

An entry written by an older build has no `--tray`, so the box reads unticked and the next
Save replaces it with one that does.

## Install it (Windows)

A downloaded exe runs from wherever it happens to be. From a command prompt in its folder,

```
.\MonSwitch.exe /install
```

copies it to `%LOCALAPPDATA%\Programs\MonSwitch\MonSwitch.exe`, points the login entry at the
copy with `--tray` and adds a Start-menu entry, printing each of those as it goes. No
elevation, no MSI, nothing machine-wide, and no window: the console is the interface, and a
step that failed makes the command exit non-zero. `--install` is the same flag spelled the
GNU way. The installed copy is not started and a running copy is not stopped — the install
says so if one is out there, and the installed copy takes over at the next login, or now if
you quit the running one and start the installed one.

In the installed copy, `.\MonSwitch.exe /uninstall` (or `--uninstall`) takes it back: the
login entry and the Start-menu entry go immediately, and the file itself at the next restart,
since a process cannot delete the image it is running. Run from anywhere else it refuses —
there is nothing there to uninstall. The config in `%APPDATA%\monswitch` is kept either way.
There is no installer on macOS — moving `MonSwitch.app` into `/Applications` is the whole
install there.

## Manual checklist

Run this on each machine after installing a build; nothing in CI can click a control.

1. Start it with no config: the window opens, a dialog says there is none, and Save refuses
   until a target input is picked.
2. Pick the other machine's input, press a hotkey, Save. The hotkey works immediately and
   after a relaunch.
3. Press **Esc**: the window goes away, the tray/menu-bar item stays and the hotkey still
   works. Minimise (Windows) does the same and puts up one tray notification, not one per
   minimise.
4. Press the **X**: it asks *Quit MonSwitch?*; Yes exits and the item goes with it. Then
   start it again and check **Quit** in that menu needs no asking.
5. Launch it again while running: the existing window comes up, no second tray icon, no
   "hotkey taken" error.
6. Unplug the monitor or let it sleep, press the hotkey: `monswitch.log` says the write
   failed and the app keeps running. Then use **Switch now** with the window shut: a dialog
   says the same thing, and the hotkey works again when the monitor is back. While the
   window is open, the controls say `reading…`; a desk that will not answer leaves the
   Target input empty but editable, with the saved number still in the field, and the
   Monitor control says `could not read`.
7. Put a different app on the hotkey you want: Save reports it in a dialog and the previous
   combo keeps working.
8. Break the config by hand (`bogus = 1`), restart: the window opens with a dialog that
   names the key, Reset rewrites the template, Save works again.
9. Focus the hotkey field and press the live combo: the monitor must not switch; Esc puts
   the old combo back. Pressing a plain letter says it needs a modifier.
10. Tick the login box, Save, sign out and back in: nothing appears on screen, the item is
    in the tray / menu bar and the hotkey works.
11. Windows only, from a copy outside `%LOCALAPPDATA%\Programs`: `.\MonSwitch.exe /install`
    prints the folder it copied to, that folder holds `MonSwitch.exe`, `HKCU\...\Run\monswitch`
    names it with `--tray`, the Start-menu entry starts it, and no running copy was stopped.
    Running `/install` from the installed copy again exits non-zero and says it is already
    installed.
12. Windows only, from the installed copy: `.\MonSwitch.exe /uninstall` reports the login entry
    and the Start-menu entry gone as soon as it prints, the file is gone after a restart, the
    config is where it always was, and `/uninstall` from any other copy refuses.

## Platform behaviour you should know

- **Windows**: the window is a modeless dialog owned by the tray icon. Esc and minimise
  hide it, the **X** asks and then destroys it, which is also what removes the icon and
  ends the message loop. A failed **Switch now** is a dialog even when the window is shut,
  because it is an answer to something you asked for; a read that failed is not, because
  the control it could not fill already says so.
- **macOS**: same window, same wording, one menu bar item instead of a tray icon, and no
  minimise button to hide behind — the red button is the question and the answer. Nothing
  is ever re-read on the main thread, so a sleeping monitor cannot freeze the window; the
  control just keeps saying `reading…` until the panel answers or the job comes back empty.
- The autostart entry on both platforms runs the same binary you are using, with `--tray`.
  Move or rename the binary and retick the box; on Windows `/install` is what puts the
  binary somewhere it will not be moved, on macOS there is no installer to do it for you.
