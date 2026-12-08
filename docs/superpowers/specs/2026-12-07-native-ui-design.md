# monswitch: native settings UI (Windows + macOS)

Design doc. Status: awaiting approval. Date: 2026-12-07.

## Intent

`monswitch` currently reads a TOML file, registers one global hotkey, and switches
the monitor's input over DDC/CI when that hotkey is released. There is no UI and no
tray icon, so configuring it means hand-editing TOML and discovering the right input
value with `monswitch list`.

The machines that need configuring are the two this app runs on: a Windows box and a
Mac Studio, both driving the same 4-input monitor. The user wants to open the app,
see which input the monitor is on, pick the input the hotkey should switch to from
the list the monitor actually reports, set the hotkey, save, and then forget about
it while it sits in the tray/menu bar. The model stays one hotkey → one target; there
is no per-input hotkey set.

Success looks like: install the app, open it once, choose the target from four
labelled options (`0x0F DisplayPort-1`, `0x11 HDMI-1`, `0x12 HDMI-2`, `0x1A USB-C`),
press a key combo, hit Save, close the window, and have the hotkey work for weeks.

## Goals

- Tray (Windows) / menu-bar (macOS) resident process that owns the global hotkey.
- A settings window with: monitor picker (when more than one is present), read-only
  current input, the monitor's allowed target inputs as a radio list or dropdown,
  hotkey capture, Save, and a status line.
- Save writes the same `config.toml` schema; nothing else needs to change to read it.
- Hotkey changes take effect immediately, without restarting the app.
- Failures are visible. A missing config, an unreachable monitor, or a rejected
  hotkey must produce a message, not a silent exit.
- The UI can always get the app working on a fresh machine, including recovering from
  a config file that does not parse (Reset to defaults), so a text editor is never the
  only way out.
- An Advanced section covers the two settings that were TOML-only: `delay_ms` and
  `pre_writes`.
- Only one instance runs: a second launch raises the existing window instead of
  competing for the hotkey.
- The existing CLI subcommands (`list`, `set`, `switch`, `config`) keep working.

## Non-goals

- More than one hotkey / jump-to-any-input.
- Arbitrary VCP writes as one-off actions (the Advanced section covers the sequenced
  pre-writes the config already supports, nothing more).
- Start at login (separate concern; LaunchAgent / Startup shortcut stay as documented).
- Code signing, SmartScreen, or Defender reputation.
- Changing how DDC/CI is spoken, or the monitor-picking heuristic.
- Localisation, theming, or any custom-drawn UI.

## Anti-goals

- Blocking the UI thread on a DDC transaction (they take 50–300 ms and can time out).
- Losing data: save must never half-write the config, and a config with unknown keys
  must fail loudly rather than be silently replaced.
- A window that closes but leaves the process with no way back (always a tray/menu).
- Shipping a build whose only path to configuration is a text file.

## Constraints

- Rust 2024, one binary per OS. No Tauri, no Electron, no webview.
- Windows binary is cross-compiled from Linux (`x86_64-pc-windows-gnu`, mingw-w64);
  macOS binary is built on the Mac Studio shell runner and shipped inside
  `Monswitch.app` with `LSUIElement`.
- CI can compile both targets but cannot exercise either GUI: the macOS runner is a
  launchd daemon with no window server, and there is no Windows runner at all. All
  visual and interaction behaviour is verified by the user on real machines.
- `global-hotkey` stays the hotkey backend (Carbon on macOS, `RegisterHotKey` on Windows).
- The config file is the single source of truth; the UI edits it, nothing else.
- `global-hotkey 0.11` already pulls `objc2` 0.6, `objc2-app-kit` 0.3 and
  `objc2-foundation`; `ui_mac.rs` uses those pinned majors rather than choosing its own,
  so no second copy of the Objective-C runtime bindings enters the graph.

## Approaches considered

- **A. eframe/egui window + `tray-icon`.** One Rust UI for both platforms, fastest to
  write, ~150 extra crates, non-native look.
- **B. Tray menu only, no window.** Smallest possible, but a menu cannot capture an
  arbitrary hotkey, which is a stated requirement.
- **C. Native per-platform UI.** Win32 dialog + tray on Windows, AppKit window +
  `NSStatusItem` on macOS. Native look and behaviour on both, roughly double the
  code, two UI files to maintain, and neither one can be tested in CI.

**Picked: C**, by the user's decision after A was recommended. The extra cost is
accepted for native appearance and behaviour.

## Design

### Crate layout

```
src/main.rs        arg parsing, dispatch, per-OS entry point
src/lib.rs         module roots for the testable parts
src/config.rs      Config, load/save, template, atomic write
src/ddc.rs         enumerate, pick monitor, capabilities → inputs, read, set
src/hotkey.rs      HotkeyController (register/re-register) + switch worker
src/vesa.rs        VCP 0x60 value → human label table
src/ui_win.rs      Win32 dialog, tray icon, message pump        (cfg(windows))
src/ui_mac.rs      AppKit window, NSStatusItem, run loop        (cfg(target_os = "macos"))
windows/monswitch.rc   icon + DIALOGEX template + version block (windows only)
build.rs           compiles the .rc for the Windows target
icon.ico           already committed (multi-size, generated from icon-macos-1024.png)
```

`tao` is removed: each platform owns its own event loop now. `winresource` is replaced
by `embed-resource`, which compiles the whole `.rc` (icon, dialog, version) with
`rc.exe`, `windres`, or `llvm-rc` as appropriate.

### lib vs bin

`src/lib.rs` holds everything that does not touch a platform API: config, the VCP
0x60 capability parser, the VESA label table, and hotkey string formatting/parsing.
That is what `cargo test` exercises, on the shared Linux runner, where no DDC backend
is needed. `src/main.rs` and the two `ui_*` modules are binary-only.

### Config

Schema unchanged: `hotkey`, `target_input`, `monitor`, `delay_ms`, `pre_writes`.
Saving uses an explicit writer that emits the same commented layout as the template,
in the same key order, so a file edited by hand stays readable. Write is atomic:
write `config.toml.tmp` in the same directory, `fsync`, `rename` over the original.
Loading keeps `deny_unknown_fields`: an unknown key surfaces an error dialog naming
the key, and Save is disabled, rather than dropping the user's data.

### Monitor and inputs

- Reuse the existing `find_monitor` heuristic (substring match on id/model/manufacturer,
  else the only DDC display present).
- The monitor picker is an editor for `config.monitor`, not read-only context: picking a
  display stores the shortest substring of its model name (falling back to its `id`)
  that still selects it uniquely, so the file stays human-readable and still matches
  after the display is replugged. With one display present the picker is hidden and
  `monitor` is left as-is, which means "the only one".
- `capabilities_string()` → parse with the `mccs` crate (already in the dependency
  graph via `ddc-hi`) → `vcp_features[0x60].values()`, which yields `u8`s with optional
  vendor names. If `0x60` is absent from the capability string, the UI falls back to a
  free-form hex field for the target value instead of inventing a list.
- Labels: vendor name from the caps when present, else the MCCS input-source table
  (`0x0F` DisplayPort-1, `0x10` DP-2, `0x11` HDMI-1, `0x12` HDMI-2, `0x1A` USB-C, and
  the rest of the standard codes), else `0xNN`. Always show the hex value too.
- "Current input" is a live `get_vcp_feature(0x60)` read, refreshed when the window
  opens and on demand; never cached in the config.

### Hotkey

One `HotkeyController` for the process lifetime holding the `GlobalHotKeyManager` and
the currently registered `HotKey`. `set(new)` parses, unregisters the old combo,
registers the new one, and reports failure to the UI (a combo already owned by another
app is the common case). On press, a worker thread takes a snapshot of the config
under an `RwLock`, sleeps `delay_ms`, runs the pre-writes and the input change, and
guards against repeats with the existing busy flag. While the hotkey field is
capturing, the global hotkey is unregistered so the combo can be pressed without
switching the monitor.

Capture produces `(modifiers, key)` and is formatted as `ctrl+alt+shift+KeyM` — the
syntax `global-hotkey` parses, and the syntax already in the config.

### Windows (`ui_win.rs`)

- `Monswitch.rc` declares `IDI_APP ICON "icon.ico"`, a `DIALOGEX` with static labels,
  a combo box for the monitor, a static for the current input, a `BS_AUTORADIOBUTTON`
  group for the target inputs, a read-only edit for the hotkey, a Save button, and a
  status static. All ids also live as `const`s in Rust.
- The dialog is modeless (`CreateDialogParamW`) with the app's own `GetMessage` /
  `DispatchMessage` pump, so the tray icon and the dialog share one thread. `WM_CLOSE`
  hides the window; quit is a tray menu item.
- Tray: `Shell_NotifyIconW` with a `WM_APP`-range callback message, icon loaded from
  the exe's own resources, `TrackPopupMenu` with Settings… / Switch now / Quit, and
  double-click opening settings.
- Async DDC: a job thread plus a `Mutex<Option<Result>>` slot per request; completion
  is signalled with `PostMessage` carrying a boxed payload pointer that the UI thread
  takes ownership of and drops. No DDC call ever runs on the UI thread.
- Capture: `SetWindowSubclass` on the hotkey edit, answering `WM_GETDLGCODE` with
  `DLGC_WANTALLKEYS`, recording `WM_KEYDOWN` plus `GetKeyState` modifiers; Esc cancels.
- Startup errors: `MessageBoxW` with the error text, then exit.

### macOS (`ui_mac.rs`)

- `objc2` + `objc2-app-kit` + `objc2-foundation`, built programmatically on the main
  thread before entering the run loop: `NSWindow` (titled, closable, non-resizable),
  `NSStackView` with an `NSPopUpButton` for the monitor, static labels for current
  input and status, an `NSButton` radio group (`NSButtonTypeRadio`) for target inputs,
  a custom `NSView` subclass for hotkey capture, and Save.
- Capture view: `acceptsFirstResponder` → true, `keyDown:` maps `NSEvent` modifier
  flags and key codes to the same `(modifiers, key)` pair the formatter takes.
- `NSStatusItem` with an `NSMenu`: Settings… (⌘,), Switch now, Quit. The window's
  close button hides it; the app never terminates itself except from Quit. The status
  item image is drawn in code as a monochrome **template** image (a simple two-panel
  monitor glyph, 18pt with a 2x representation, `setTemplate: true`) so it inverts
  correctly in dark mode and in the menu bar. No new asset file; if a designed glyph
  is wanted later, adding an 18/36px PNG and copying it into `Contents/Resources` is
  the whole change.
- Activation policy `Accessory` (no Dock icon, matches the bundle's `LSUIElement`);
  showing the window calls `activateIgnoringOtherApps: true` so the dialog takes focus.
- Async DDC: a `std::thread` does the transaction and marshals the result back to the
  main thread with `dispatch_async_f` (or an equivalent main-queue hop), where it
  updates the controls. Nothing blocking runs on the main thread.
- Startup errors: `NSAlert` before entering the run loop.

### Advanced section

A collapsed "Advanced" area under the main controls holds the two settings that used to
be TOML-only, so the GUI can still configure a machine whose switch needs a vendor
quirk:

- `delay_ms`: a numeric field, validated to 0–5000.
- `pre_writes`: one text field holding the ordered list in a compact form,
  `0xE7=0x01, 0xE8=0x02` (VCP code = value, comma separated, empty for none). It is
  parsed and re-serialised by a pure function in `lib` with its own tests, and the
  field turns red with the offending token on Save if it does not parse. A text field
  rather than a row editor: the list is one or two entries in practice, and this keeps
  both native UIs small.

### Startup behaviour

- No arguments → GUI. If the config is missing, the window opens as the first-run
  configurator: defaults filled in (`hotkey = ctrl+alt+shift+KeyM`), target list loaded,
  Save disabled until an input is chosen. If the config is invalid, the window opens
  with the parse error in the status line and Save disabled, plus a **Reset to
  defaults** button that rewrites the template after a confirmation — that button is
  the way out of a hand-corrupted file without leaving the app.
- If the config is fine, the app starts hidden in the tray.
- `list`, `set <n>`, `switch`, `config` → unchanged CLI behaviour, no UI, no tray.
- `run` → treated exactly like no arguments (the tray app replaces the old headless loop).

### Single instance

A second launch would register the same hotkey, fail, and look like a phantom app, so
the process takes an exclusive lock first (named mutex `Local\monswitch` on Windows,
`flock` on `config_dir()/lock` on macOS). If the lock is held, the new process asks the
running one to show its window and exits without touching the hotkey. Windows: a
`FindWindowW` on a fixed window class plus a custom message. macOS: a distributed
notification posted to the running instance. The running instance always has a tray
item, so there is never a process with no way to reach it.

## Verification

- CI: both targets compile and link; the Windows job asserts the PE `.rsrc` section is
  present; the macOS job asserts the bundle's `Info.plist` parses and `codesign --verify`
  passes. The Windows job installs `binutils-mingw-w64-x86-64` explicitly (that is where
  `windres` lives) and `build.rs` fails the build when no resource compiler can be found,
  rather than letting `embed-resource` no-op into an iconless exe. `rc.exe` keeps working
  for native MSVC builds. A new `test` job runs `cargo test` on the shared Docker runner
  for the pure logic: capability-string parsing (including the `60(0F 11 12 1A)` →
  15/17/18/26 case), VESA labels, hotkey format/parse round-trip, the `pre_writes`
  compact-form parser, config round-trip and atomic write.
- Not verifiable in CI, verified by hand: both GUIs, tray menus, hotkey capture,
  window hide/show, and the actual DDC switch. A short manual checklist ships in the
  README so both machines are tested the same way.
- Windows: no runner, so the cross-compiled exe is tested by the user on the Windows box.
- macOS: the runner cannot open a window; the bundle is tested by the user on the Mac.

## Left to the builder

- Exact control ids, sizes, and layout inside each dialog/window.
- Whether the target list is a radio group or a dropdown. **Settled: dropdown on both**
  (Win32 combo box, `NSPopUpButton`), because the number of inputs is only known at
  runtime and a resource dialog cannot declare a variable number of controls.
- The concrete completion mechanism for async results, as long as no DDC call runs on
  the UI thread and no payload is leaked.
- Wording of labels and error messages.
- Whether the tray menu also lists the inputs as a shortcut (nice-to-have, not required).
