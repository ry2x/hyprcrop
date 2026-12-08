# HyprCrop

[![MIT License](https://img.shields.io/badge/license-MIT-blue.svg?style=flat)](./LICENSE) [![Release](https://github.com/ry2x/hyprcrop/actions/workflows/release.yml/badge.svg)](https://github.com/ry2x/hyprcrop/releases)

HyprCrop is a Wayland screenshot tool for Hyprland and MangoWM. Capture a
region, a window, a monitor, or the entire desktop. Run `hyprcrop freeze` to
freeze the desktop and choose what to capture from an overlay.

![Freeze mode toolbar with region, window, monitor, all monitors, and cancel buttons](./bar.png)

[Install](#installation) · [Usage](#usage) · [Keybindings](#keybindings) · [Configuration](#configuration)

## Installation

### Arch Linux (AUR)

Install either the [source package](https://aur.archlinux.org/packages/hyprcrop)
or the [prebuilt package](https://aur.archlinux.org/packages/hyprcrop-bin).

```sh
yay -S hyprcrop       # Build from source
```

```sh
yay -S hyprcrop-bin   # Install the prebuilt binary
```

### GitHub Releases

Download the Linux x86-64 `hyprcrop` binary from [GitHub Releases](https://github.com/ry2x/hyprcrop/releases).
From the download directory, install it into a directory on your `PATH`.

```sh
install -Dm755 ./hyprcrop "$HOME/.local/bin/hyprcrop"
```

### Build from source

Use the stable Rust toolchain. The release build on Debian-based systems uses
`libwayland-dev` and `pkg-config`. For a stable build, check out a
[release tag](https://github.com/ry2x/hyprcrop/tags) before running Cargo.

```sh
git clone https://github.com/ry2x/hyprcrop.git
cd hyprcrop
cargo build --release --locked
install -Dm755 target/release/hyprcrop "$HOME/.local/bin/hyprcrop"
```

### Runtime requirements

Run HyprCrop inside a Hyprland or MangoWM Wayland session. HyprCrop detects the
compositor from its IPC socket. Set `HYPRCROP_COMPOSITOR=hyprland` or
`HYPRCROP_COMPOSITOR=mango` to choose one explicitly.

| Requirement | Used for |
| --- | --- |
| `wl-clipboard` | Copying the saved PNG with `wl-copy` |
| `slurp` | Selecting a region with `hyprcrop crop` |
| Desktop notification daemon | Showing capture notifications over D-Bus |
| `xdg-open` | Opening screenshots from the default notification action |
| [Nerd Font](https://www.nerdfonts.com/) | Displaying the default freeze toolbar glyphs |

## Usage

```text
hyprcrop [--config <FILE>] <SUBCOMMAND>
```

| Subcommand | What it does |
| --- | --- |
| `crop` | Selects a region with `slurp` and captures it |
| `window [ADDRESS]` | Captures the focused window or the specified visible window |
| `monitor` | Captures the focused monitor |
| `all` | Captures all monitors in one image |
| `freeze` | Freezes the desktop so you can choose what to capture |
| `generate-config` | Writes a default TOML configuration |

Each capture saves a PNG. If a filename is taken, HyprCrop adds a numbered
suffix such as `-1.png`. After a successful clipboard copy, HyprCrop prints the
saved path to stdout. Desktop notifications are enabled by default.

### Freeze mode

Run `hyprcrop freeze` and select a mode in the toolbar.

| Mode | How to capture |
| --- | --- |
| Crop | Drag to select a rectangle |
| Window | Hover over a window and click it |
| Monitor | Hover over a monitor and click it |
| All | Click the button to capture all monitors immediately |
| Close | Click the button or press `Escape` to cancel |

On MangoWM, window selection uses visible clients and the focused-client
signal. Selection can be ambiguous when unfocused windows overlap, and the
overlay skips separate hit testing for panels.

### Window capture

Pass an address to capture a visible window without focusing it first.
Hyprland uses a `0x`-prefixed hexadecimal address. MangoWM uses the decimal
`id` from its client list. [MangoWM IPC documentation](https://mangowm.github.io/docs/wm/ipc/)

```sh
# Hyprland
hyprctl -j clients
hyprcrop window 0x123456

# MangoWM
mmsg get all-clients
hyprcrop window 123456
```

Both compositors default to Wayland screencopy, so overlapping windows can
appear in the saved image. The `window` subcommand crops the output containing
the capture rectangle's top-left corner. A window spanning multiple outputs
is clipped to that output. If the corner lies outside every output, the
command fails. [Off-screen windows](https://github.com/ry2x/hyprcrop/issues/47) ·
[Windows spanning outputs](https://github.com/ry2x/hyprcrop/issues/53)

On Hyprland, set `window_use_toplevel_export = true` to capture the window
surface directly in `window` and in freeze mode. HyprCrop falls back to
screencopy if the export fails.

## Keybindings

### Hyprland

Add these bindings to `~/.config/hypr/hyprland.lua`.

```lua
hl.bind("SUPER + S", hl.dsp.exec_cmd("hyprcrop monitor"))
hl.bind("SUPER + SHIFT + S", hl.dsp.exec_cmd("hyprcrop freeze"))
hl.bind("Print", hl.dsp.exec_cmd("hyprcrop all"))
```

Use this syntax if your session loads `~/.config/hypr/hyprland.conf`.

```ini
bind = SUPER, S, exec, hyprcrop monitor
bind = SUPER SHIFT, S, exec, hyprcrop freeze
bind = , Print, exec, hyprcrop all
```

### MangoWM

Add these bindings to `~/.config/mango/config.conf`.

```ini
bind=NONE,Print,spawn,hyprcrop all
bind=SHIFT,Print,spawn,hyprcrop crop
bind=CTRL+SHIFT,Print,spawn,hyprcrop window
bind=CTRL+SUPER,Print,spawn,hyprcrop freeze
```

## Configuration

HyprCrop uses `$XDG_CONFIG_HOME/hyprcrop/config.toml` (usually
`~/.config/hyprcrop/config.toml`). It uses built-in defaults when the file is
absent. Generate a config to see all settings and their defaults.

```sh
hyprcrop generate-config
hyprcrop -c "$HOME/.config/hyprcrop/work.toml" generate-config
hyprcrop -c "$HOME/.config/hyprcrop/work.toml" freeze
```

`-c <FILE>` and `--config <FILE>` work with every subcommand. Use
`generate-config --force` to overwrite the selected configuration file.

| Setting | What it controls |
| --- | --- |
| `save_path` | Screenshot directory. Defaults to `Screenshots` inside the XDG Pictures directory, or `~/Screenshots` if the Pictures directory is unset. |
| `filename_pattern` | The `strftime` pattern for the filename. Defaults to `hyprsnap_%Y%m%d_%H%M%S`. HyprCrop appends `.png`. |
| `toolbar_position` | Where the freeze toolbar appears. Accepts `top` (default), `bottom`, `left`, or `right`. |
| `capture_window_border` | Includes the Hyprland window border in screencopy crops. Defaults to `false`. |
| `window_use_toplevel_export` | Enables direct window capture on Hyprland. Defaults to `false`. |
| `[freeze_glyphs]` | Toolbar labels and text size. Use ordinary characters if you prefer labels that work without a Nerd Font. |
| `[freeze_buttons]` | Shows or hides individual toolbar buttons. With all capture buttons hidden, drag to select a region. |
| `[freeze_colors]` | Uses CSS hex colors for the overlay, toolbar, buttons, and selection frames. |
| `[notifications]` | Enables notifications and customizes their text and Open action. |

The default notification action runs `xdg-open`. To use another application,
set `success_action` to a command such as `"swayimg {path}"`. HyprCrop appends
the path if the command omits `{path}`. Set `success_timeout = 0` to send
the notification without an Open action, or set `enabled = false` to disable
notifications.

<details>

<summary>Matugen theme example</summary>

- `~/.config/matugen/config.toml`

```toml
[templates.hyprcrop]
input_path = '~/.config/matugen/templates/matugen-hyprcrop.toml'
output_path = '~/.config/hyprcrop/config.toml'
```

- `~/.config/matugen/templates/matugen-hyprcrop.toml`

```toml
save_path = "~/Pictures/Screenshots"
filename_pattern = "grim-%Y-%m-%d_%H%M_%S"
toolbar_position = "top"
capture_window_border = false
window_use_toplevel_export = true

[freeze_glyphs]
crop = "󰆟"
window = ""
monitor = "󰍹"
all = "󰁌"
cancel = "󰖭"

[notifications]
enabled = true
success_action = "swayimg"
success_timeout = 5000
success_summary = "Screenshot saved"
success_body = "{path}"
error_summary = "Screenshot failed"
error_body = "{error}"

[freeze_colors.overlay]
background = "#00000059"

[freeze_colors.toolbar]
background = "{{ colors.background.default.hex }}D9"

[freeze_colors.button]
idle_background = "{{ colors.surface.default.hex }}"
idle_text = "{{ colors.on_surface.default.hex }}"
active_background = "{{ colors.primary.default.hex }}"
active_text = "{{ colors.on_primary.default.hex }}"
hover_background = "{{ colors.tertiary.default.hex }}"
hover_text = "{{ colors.on_tertiary.default.hex }}"

[freeze_colors.cancel_button]
idle_background = "{{ colors.error.default.hex }}"
idle_text = "{{ colors.on_error.default.hex }}"
hover_background = "#D44A47FF"
hover_text = "#FFFFFFFF"

[freeze_colors.window_frame]
fill_idle = "{{ colors.primary_container.default.hex }}33"
fill_hovered = "{{ colors.primary.default.hex }}8C"
stroke_idle = "{{ colors.outline.default.hex }}"
stroke_hovered = "{{ colors.outline.default.hex }}"
label_text = "{{colors.on_surface.default.hex}}"
hint_text = "{{ colors.on_surface.default.hex }}E6"

[freeze_colors.monitor_frame]
fill_idle = "{{ colors.primary_container.default.hex }}33"
fill_hovered = "{{ colors.primary.default.hex }}8C"
stroke_idle = "{{ colors.outline.default.hex }}"
stroke_hovered = "{{ colors.outline.default.hex }}"
label_text = "{{colors.on_surface.default.hex}}"
hint_text = "{{ colors.on_surface.default.hex }}E6"
name_text_idle = "{{ colors.on_surface.default.hex }}80"

[freeze_colors.crop_frame]
stroke = "{{ colors.primary.default.hex }}"
label_text = "{{ colors.tertiary.default.hex }}"
```

</details>
