# MonSwitch

One global hotkey switches a monitor's input to the other computer, over DDC/CI. Windows
and macOS (Apple Silicon), one codebase, a tray icon or menu-bar item instead of a window in
the way.

## Why this exists

Plenty of monitors ship with a built-in KVM: the keyboard and mouse plug into the monitor and
it forwards them to whichever computer it is showing. Switching is supposed to be the
monitor's own job — an input button, or a vendor hotkey. On a lot of panels that hotkey is
missing, broken, or only exists inside a Windows-only utility. Mine (an ASUS PG32UCWM) has no
working hotkey at all, which is why this app exists.

Because the keyboard hangs off the monitor's USB hub, only the computer currently on screen
receives a keystroke. So each machine gets the same hotkey, configured with the *other*
machine's input value, and pressing it always means "switch to the other computer". No extra
hardware, no network, nothing installed on the machine you are switching away from.

The protocol is DDC/CI — the same one the monitor's own buttons use — so it is vendor-neutral:
any panel that honours VCP `0x60` (Input Select) works. Current input is read live, the target
list comes from the monitor's own capability string, and a monitor that publishes nothing can
be given the number by hand.

## Requirements

- Windows 10 or 11 (x64), or macOS 12+ on Apple Silicon.
- DDC/CI enabled in the monitor's OSD. Usually on by default; some brands bury it under
  *Other Settings → DDC/CI*.
- Keyboard and mouse on the monitor's USB hub. If they are plugged into one of the computers,
  that computer is the only one that will ever see the hotkey.

## Download

Every `v*` tag publishes a GitHub Release with both platforms on it: `MonSwitch.exe` for
Windows and `MonSwitch.app` for macOS, built by the GitLab pipeline. Both are unsigned, so
each OS blocks the first launch until you say otherwise — that is what the next two sections
are about.

## Install — Windows

1. Download `MonSwitch-vX.Y.Z-windows-x64.zip` and extract `MonSwitch.exe`.
2. Run it once. SmartScreen says *Windows protected your PC* because the binary is unsigned:
   **More info → Run anyway**.
3. Install it for this user. In PowerShell or Terminal, in the folder you extracted to:

   ```
   .\MonSwitch.exe /install
   ```

   That copies the exe to `%LOCALAPPDATA%\Programs\MonSwitch\MonSwitch.exe`, adds a
   Start-menu entry, and points the login entry at that copy with `--tray`. No administrator
   rights, no MSI, nothing machine-wide — and no window opens; the console is the interface,
   and the command exits non-zero if a step failed.
4. Start **MonSwitch** from the Start menu. It opens its window: pick the other machine's
   input, press the hotkey you want, Save.

If you skip step 3, the exe still runs from wherever it sits. Keep it somewhere permanent
first, because the login entry points at that path — and ticking *Start with Windows* from a
copy in `Downloads` is how you end up with a login that starts nothing after a cleanup.

## Uninstall — Windows

From the installed copy:

```
.\MonSwitch.exe /uninstall
```

The login entry and the Start-menu entry go immediately; the exe itself is deleted at the next
restart, because a running program cannot delete its own image. Your settings in
`%APPDATA%\monswitch` are kept — delete that folder too if you want a clean sweep.

If you never ran `/install`: quit from the tray, untick *Start with Windows* and Save, then
delete the exe and `%APPDATA%\monswitch`.

## Install — macOS

1. Download `MonSwitch-vX.Y.Z-macos-arm64.zip` and unzip it.
2. Drag `MonSwitch.app` into `/Applications`. Running it from `~/Downloads` mostly works, but
   macOS then treats the bundle as translocated and read-only, which is one of the ways a
   settings save fails.
3. Clear the quarantine flag — Gatekeeper refuses an unsigned, downloaded bundle:

   ```
   xattr -dr com.apple.quarantine /Applications/MonSwitch.app
   ```

   Right-clicking the app and choosing **Open** once does the same thing through the UI.
4. Open it. A menu-bar icon appears; there is no Dock icon by design.
5. Set the hotkey and the other machine's input in the window, Save. Tick *Start at login* if
   you want it back after a reboot.

## Uninstall — macOS

1. Untick *Start at login* and Save — that disables the LaunchAgent and deletes
   `~/Library/LaunchAgents/io.dotslash.monswitch.plist`. (If the app is already gone, run
   `launchctl disable gui/$(id -u)/io.dotslash.monswitch` and delete that plist by hand.)
2. **Quit** from the menu-bar menu.
3. Drag `/Applications/MonSwitch.app` to the Trash.
4. Settings are left behind on purpose; delete `~/.config/monswitch` and, if it exists,
   `~/Library/Application Support/monswitch` for a clean sweep.

## When the OS blocks something

**Windows — SmartScreen, "Windows protected your PC".** The binary is unsigned. *More info →
Run anyway*, once per downloaded file. Code signing removes this, and costs money.

**Windows — "You need permission from an administrator".** You do not, and MonSwitch never
asks: the install is per-user (`%LOCALAPPDATA%`, `HKCU`). If Windows asks, you are running
something else's installer.

**macOS — "cannot be opened because the developer cannot be verified".** Quarantine, not
damage. Clear it with the `xattr` command above, or right-click → **Open** → **Open**.

**macOS — "MonSwitch.app is damaged and should be moved to the Trash".** Same flag, same fix.
macOS says this for any unsigned bundle it downloaded, including perfectly good ones.

**macOS — settings will not save, or the app forgets them.** macOS can refuse writes to
`~/Library/Application Support/monswitch`, typically when the bundle is still translocated in
`~/Downloads` or the folder carries a restrictive ACL after a restore. MonSwitch does not
depend on that path: it falls back to `~/.config/monswitch/config.toml`, and to the temp
directory as a last resort. `MonSwitch config` prints the file actually in use, and every save
error names it. Moving the bundle to `/Applications` and clearing quarantine is what usually
gets you the normal location back.

**macOS — no accessibility or input-monitoring prompt.** Correct: MonSwitch registers a system
hotkey, it does not tap the keyboard, so it needs neither permission.

**The monitor ignores the switch.** Turn DDC/CI on in the monitor's OSD, make sure the right
panel is picked in the *Monitor* combo (two identical-looking entries is normal on Windows —
the model name comes from the panel itself), and check the value against the monitor's own
OSD. `MonSwitch caps` prints what the panel actually declares.

## First run

With no config, the window opens with a dialog saying there is none, and Save refuses until a
target input is chosen. The template it writes, with the explanatory comments trimmed:

```toml
hotkey = "ctrl+alt+shift+KeyM"   # same physical keys on both machines
target_input = 0x00              # the OTHER machine's input value; 0 means unset
monitor = "PG32UCWM"             # substring of the panel's name; optional
delay_ms = 0                     # raise to ~150 only if the keys go to the wrong host

# only needed if the keyboard/mouse don't follow the input change
# [[pre_writes]]
# code = 0xE7
# value = 0x01
```

## Settings

Started with no argument, MonSwitch opens its window; `--tray` starts it in the tray (Windows)
or the menu bar (macOS) with nothing on screen, which is what the login entry uses. Either way
the item stays there for the whole run, so the hotkey keeps working with no window open. Its
menu has **Settings…**, **Switch now** and **Quit**.

**Esc** puts the window away. On Windows the minimise button does the same and says so once
with a tray notification; on macOS minimise hides the window to the menu bar, since an
accessory app has no Dock tile to shrink into. The **X** asks *Quit MonSwitch?* and then ends
the app; **Quit** in the menu ends it without asking. Launching a second time raises the window
of the copy that is already running instead of competing for the hotkey.

The window is the whole configuration; the config file is just where it is stored. It has no
status text: while a monitor is being read, the control that waits for it says `reading…` in
place of its list, and everything that can go wrong is a dialog.

- **Monitor** — the panels that answer DDC/CI. Picking one stores a short unique part of the
  name the panel publishes in its own capability string. Shown only when more than one panel
  answers.
- **Current input** — read live from VCP `0x60`. Information, not a setting. `—` means the
  panel did not answer.
- **Target input** — the inputs the monitor says it has, as plain VCP numbers (`15`, `17`,
  `18`, `26`). If the monitor does not publish that list, the field is empty but editable:
  type the number (decimal or `0x`) the OSD or a tool like ControlMyMonitor shows for that
  port. `0` means unset and is never offered.
- **Hotkey** — click the field and press the combination you want. Esc cancels. The old hotkey
  is released while the field has focus, so pressing the old combo does not switch the monitor
  mid-capture. A combination another app already owns is refused, and the previous one keeps
  working.
- **Save** writes the config file and re-registers the hotkey. **Reset** rewrites the shipped
  template after asking, which is the way out of a config file that no longer parses.

Startup problems — a missing or unparseable config, target input `0`, a hotkey another app
owns — open the window and name the reason in a dialog instead of exiting silently.

## Commands

Shown below as `MonSwitch <command>`. On Windows that is `MonSwitch.exe <command>`; on macOS
the binary lives inside the bundle, so it is
`/Applications/MonSwitch.app/Contents/MacOS/monswitch <command>`.

| Command | What it does |
|---|---|
| `MonSwitch` | Runs the tray app and opens its window; press the hotkey to switch |
| `MonSwitch --tray` | Runs it hidden in the tray — what start-at-login uses |
| `MonSwitch run` | Same as `--tray`, spelled the way it always was |
| `MonSwitch list` | Lists the monitors it can see and their current Input Select value |
| `MonSwitch set 26` | Switches the input right away (decimal or `0x`), good for testing values |
| `MonSwitch switch` | Does exactly what the hotkey does, once |
| `MonSwitch config` | Prints the config file path in use |
| `MonSwitch caps` | Dumps each monitor's capability string and how long the read took — for a panel that will not list its inputs |
| `MonSwitch.exe /install` | Windows only: per-user install, described above. `/uninstall` reverses it |

## Config

The window writes this file for you; edit it by hand only for what the window does not show
(`delay_ms`, `pre_writes`). The first run creates it at:

- Windows: `%APPDATA%\monswitch\config.toml`
- macOS: `~/Library/Application Support/monswitch/config.toml`, or `~/.config/monswitch/config.toml`
  when that path refuses writes

`MonSwitch config` prints the one in use. Logs are written to `monswitch.log` in the same
folder, and to the temp directory if even that fails.

## Start at login

Tick **Start with Windows** / **Start at login** in the window and Save. That is the whole
setup: on Windows it writes `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\monswitch`
with the quoted path of the running exe and `--tray` after it; on macOS it writes and enables
`~/Library/LaunchAgents/io.dotslash.monswitch.plist`, whose `ProgramArguments` are the binary
and `--tray`. Untick and Save to remove either. The flag is why a login does not put a window
in front of you; double-clicking the app still opens one.

Both point at **where the executable is at the time you tick the box**, so put it somewhere
permanent first (`%LOCALAPPDATA%\Programs\MonSwitch\` on Windows, `/Applications/MonSwitch.app`
on macOS). Move the file afterwards and the entry points at nothing; retick it from the new
location. On Windows `MonSwitch.exe /install` does that move for you.

An entry written by an older build has no `--tray`, so the box reads unticked and the next Save
replaces it with one that does.

## Troubleshooting

- **Two identical monitors in the combo.** Windows' DDC backend reports no EDID, so the name
  comes from the panel's own capability string. If two panels declare input lists, MonSwitch
  refuses to guess and names them — pick the one you are looking at.
- **Target list is empty.** The panel published no capability string, or the read timed out.
  Type the value by hand; it is the number the OSD or ControlMyMonitor shows.
- **Hotkey does nothing, macOS beeps.** A beep means no app claimed the key: the hotkey was
  never registered, which on macOS is almost always a failed Save. Check that settings save
  (`MonSwitch config`) and look at the log.
- **Logs.** `monswitch.log` next to the config file, or `/tmp/monswitch.log` when the config
  directory refused the write. Every switch line names the panel it wrote to.

## Building it yourself

Needs Rust (https://rustup.rs). On Windows you also need the MSVC build tools; on macOS, the
Xcode command line tools.

```
cargo build --release
```

The binary ends up at `target/release/monswitch`. CI ships it as `MonSwitch.exe` on Windows and
wraps it in `MonSwitch.app` on macOS (that bundle is also where the macOS icon comes from; a
local `cargo build` gives you just the binary).

Prebuilt macOS (Apple Silicon) binaries come from the `build:macos` job in the GitLab pipeline:
push a `v*` tag, or run a pipeline from the web UI, then download the `MonSwitch.app` artifact
from the pipeline page. The Windows `MonSwitch.exe` is cross-compiled by the `build:windows`
job on the shared Docker runner (mingw-w64, no Windows machine involved).

## Manual test checklist

Run this on each machine after installing a build; nothing in CI can click a control.

1. Start it with no config: the window opens, a dialog says there is none, and Save refuses
   until a target input is picked.
2. Pick the other machine's input, press a hotkey, Save. The hotkey works immediately and
   after a relaunch.
3. Press **Esc**: the window goes away, the tray/menu-bar item stays and the hotkey still
   works. Minimise does the same — one tray notification on Windows, nothing on macOS.
4. Press the **X**: it asks *Quit MonSwitch?*; Yes exits and the item goes with it. Then start
   it again and check **Quit** in that menu needs no asking.
5. Launch it again while running: the existing window comes up, no second tray icon, no
   "hotkey taken" error.
6. Unplug the monitor or let it sleep, press the hotkey: `monswitch.log` says the write failed
   and the app keeps running. Then use **Switch now** with the window shut: a dialog says the
   same thing, and the hotkey works again when the monitor is back. While the window is open
   the controls say `reading…`; a desk that will not answer leaves the Target input empty but
   editable, with the saved number still in the field, and the Monitor control says
   `could not read`.
7. Put a different app on the hotkey you want: Save reports it in a dialog and the previous
   combo keeps working.
8. Break the config by hand (`bogus = 1`), restart: the window opens with a dialog that names
   the key, Reset rewrites the template, Save works again.
9. Focus the hotkey field and press the live combo: the monitor must not switch; Esc puts the
   old combo back. Pressing a plain letter says it needs a modifier.
10. Tick the login box, Save, sign out and back in: nothing appears on screen, the item is in
    the tray / menu bar and the hotkey works.
11. Windows only, from a copy outside `%LOCALAPPDATA%\Programs`: `.\MonSwitch.exe /install`
    prints the folder it copied to, that folder holds `MonSwitch.exe`, `HKCU\...\Run\monswitch`
    names it with `--tray`, the Start-menu entry starts it, and no running copy was stopped.
    Running `/install` from the installed copy again exits non-zero and says it is already
    installed.
12. Windows only, from the installed copy: `.\MonSwitch.exe /uninstall` reports the login entry
    and the Start-menu entry gone as soon as it prints, the file is gone after a restart, the
    config is where it always was, and `/uninstall` from any other copy refuses.

## Platform behaviour you should know

- **Windows**: the window is a modeless dialog owned by the tray icon. Esc and minimise hide it,
  the **X** asks and then destroys it, which is also what removes the icon and ends the message
  loop. A failed **Switch now** is a dialog even when the window is shut, because it is an
  answer to something you asked for; a read that failed is not, because the control it could
  not fill already says so.
- **macOS**: same window, same wording, one menu-bar item instead of a tray icon. The red
  button is the question and the answer; the yellow one hides the window instead of
  minimising, because an accessory app has no Dock tile. Nothing is ever read on the main
  thread, so a sleeping monitor cannot freeze the window.
- The autostart entry on both platforms runs the same binary you are using, with `--tray`.
  Move or rename the binary and retick the box; on Windows `/install` is what puts the binary
  somewhere it will not be moved, on macOS there is no installer to do it for you.
