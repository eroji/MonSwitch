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
| `monswitch list` | Lists the monitors it can see and the current Input Select (VCP 0x60) value |
| `monswitch set 0x0F` | Switches the input right away (good for testing values) |
| `monswitch switch` | Does exactly what the hotkey does, once |
| `monswitch config` | Prints the config file path |
| `monswitch` | Runs in the background and listens for the hotkey |

The first time it runs, it writes a config template here:

- Windows: `%APPDATA%\monswitch\config.toml`
- macOS: `~/Library/Application Support/monswitch/config.toml`

Logs are written to `monswitch.log` in the same folder.

## Config

```toml
hotkey = "ctrl+alt+shift+KeyM"   # same physical keys on both machines
target_input = 0x1B              # the OTHER machine's input value
monitor = "PG32UCWM"
delay_ms = 150

# only needed if the keyboard/mouse don't follow the input change
# [[pre_writes]]
# code = 0xE7
# value = 0x01
```

## Start at login

- **Windows:** put a shortcut to `monswitch.exe` in `shell:startup`. It's a GUI-subsystem
  binary, so no console window opens.
- **macOS:** use a LaunchAgent in `~/Library/LaunchAgents/` with `RunAtLoad` and `KeepAlive`
  pointing at `/Applications/Monswitch.app/Contents/MacOS/monswitch`. It runs without a Dock icon.
