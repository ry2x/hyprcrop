# HyprCrop

[![MIT License](https://img.shields.io/badge/license-MIT-blue.svg?style=flat)](./LICENSE) [![Release](https://github.com/ry2x/hyprcrop/actions/workflows/release.yml/badge.svg)](https://github.com/ry2x/hyprcrop/releases)

HyprCrop is a Wayland screenshot tool for Hyprland and MangoWM. Capture a
region, a window, a monitor, or the entire desktop—or run `hyprcrop freeze` to
freeze the screen and pick a target interactively from an overlay.

![Freeze mode toolbar with region, window, monitor, all monitors, and cancel buttons](./bar.png)

[Installation](#installation) · [Usage](#usage) · [Keybindings](#keybindings) · [Configuration](#configuration)

## Installation

### Arch Linux (AUR)

Install either the prebuilt binary ([`hyprcrop-bin`](https://aur.archlinux.org/packages/hyprcrop-bin))
or the source package ([`hyprcrop`](https://aur.archlinux.org/packages/hyprcrop)):

```sh
yay -S hyprcrop-bin   # Prebuilt binary
```

```sh
yay -S hyprcrop       # Build from source
```

### GitHub Releases

Download the Linux x86-64 `hyprcrop` binary from [GitHub Releases](https://github.com/ry2x/hyprcrop/releases)
and install it into a directory on your `PATH`:

```sh
install -Dm755 ./hyprcrop "$HOME/.local/bin/hyprcrop"
```

### Build from source

Requires the stable Rust toolchain, `pkg-config`, and Wayland development
headers (`libwayland-dev` on Debian/Ubuntu). To build a release version instead
of the latest commit, check out a [release tag](https://github.com/ry2x/hyprcrop/tags)
before compiling:

```sh
git clone https://github.com/ry2x/hyprcrop.git
cd hyprcrop
cargo build --release --locked
install -Dm755 target/release/hyprcrop "$HOME/.local/bin/hyprcrop"
```

### Runtime requirements

HyprCrop must be run inside a Hyprland or MangoWM Wayland session. It detects
the active compositor automatically from its IPC socket; set
`HYPRCROP_COMPOSITOR=hyprland` or `HYPRCROP_COMPOSITOR=mango` to choose one
explicitly.

| Requirement | Needed | Purpose |
| --- | --- | --- |
| `wl-clipboard` | Yes | Copies saved PNGs to the clipboard via `wl-copy` |
| `slurp` | For `crop` | Selects a region interactively in `hyprcrop crop` |
| Desktop notification daemon | Optional | Displays capture notifications over D-Bus |
| `xdg-open` | Optional | Opens screenshots via the default notification **Open** action |
| [Nerd Font](https://www.nerdfonts.com/) | Optional | Renders the default freeze toolbar icons (customizable in config) |

## Usage

```text
hyprcrop [-c | --config <FILE>] <SUBCOMMAND>
```

| Subcommand | Description |
| --- | --- |
| `crop` | Select a region with `slurp` and capture it |
| `window [ADDRESS]` | Capture the focused window, or a specific visible window by address/ID |
| `monitor` | Capture the focused monitor |
| `all` | Capture all monitors into a single image |
| `freeze` | Freeze the screen and choose what to capture from the overlay |
| `generate-config [--force]` | Write a default TOML config (`--force` overwrites an existing file) |

Each capture saves a PNG (appending a numbered suffix such as `-1.png` if the
filename already exists), copies the image to the clipboard, prints the saved
path to stdout, and sends a desktop notification by default.

If the PNG was saved but the clipboard copy failed, the path is still printed
to stdout. HyprCrop reports the clipboard failure on stderr and in the desktop
notification. It exits with status `127` if it cannot start `wl-copy`, or `1`
for other clipboard errors. When both steps succeed, HyprCrop exits with `0`.

### Freeze mode

Run `hyprcrop freeze` and pick an option from the toolbar:

| Button | Action |
| --- | --- |
| **Crop** | Drag to select a rectangle |
| **Window** | Hover over a window and click to capture it |
| **Monitor** | Hover over a monitor and click to capture it |
| **All** | Capture all monitors immediately |
| **Cancel** | Close the overlay (or press `Escape`) |

> [!NOTE]
> On MangoWM, window selection relies on visible client bounds and focus state
> rather than full stacking order or layer-surface geometry. Picking between
> overlapping unfocused windows can be ambiguous, and layer-shell panels are not
> hit-tested separately.

### Window capture

Pass a window identifier to capture a visible window without focusing it first.
Hyprland expects a `0x`-prefixed hexadecimal address, while MangoWM expects the
decimal `id` from its client list (see the
[MangoWM IPC documentation](https://mangowm.github.io/docs/wm/ipc/)).

```sh
# Hyprland
hyprctl -j clients
hyprcrop window 0x123456

# MangoWM
mmsg get all-clients
hyprcrop window 123456
```

By default, both compositors capture windows via Wayland screencopy, so
overlapping windows may appear in the saved image. Both `hyprcrop window` and
`hyprcrop window [ADDRESS]` capture the visible portion of the window at native
resolution when one monitor covers the entire visible region, including on
mirrored displays. For windows spanning multiple monitors,
HyprCrop combines the visible portions at one image pixel per logical desktop
pixel, matching freeze mode. This keeps the window aligned across different
display scales and downsamples HiDPI areas. Gaps between monitors are transparent.
A completely off-screen window produces an error.

On Hyprland, set `window_use_toplevel_export = true` to capture the window
surface directly in both `window` and `freeze` modes, falling back to screencopy
if the export fails.

## Keybindings

### Hyprland

In `~/.config/hypr/hyprland.conf`:

```ini
bind = SUPER, S, exec, hyprcrop monitor
bind = SUPER SHIFT, S, exec, hyprcrop freeze
bind = , Print, exec, hyprcrop all
```

Or, if you use `~/.config/hypr/hyprland.lua`:

```lua
hl.bind("SUPER + S", hl.dsp.exec_cmd("hyprcrop monitor"))
hl.bind("SUPER + SHIFT + S", hl.dsp.exec_cmd("hyprcrop freeze"))
hl.bind("Print", hl.dsp.exec_cmd("hyprcrop all"))
```

### MangoWM

In `~/.config/mango/config.conf`:

```ini
bind=NONE,Print,spawn,hyprcrop all
bind=SHIFT,Print,spawn,hyprcrop crop
bind=CTRL+SHIFT,Print,spawn,hyprcrop window
bind=CTRL+SUPER,Print,spawn,hyprcrop freeze
```

## Configuration

HyprCrop reads `$XDG_CONFIG_HOME/hyprcrop/config.toml` (typically
`~/.config/hyprcrop/config.toml`) and falls back to built-in defaults when the
file does not exist. Run `generate-config` to create a file containing all
options and their default values:

```sh
# Write the default config (add --force to overwrite)
hyprcrop generate-config

# Generate and use a custom config file
hyprcrop -c "$HOME/.config/hyprcrop/work.toml" generate-config
hyprcrop -c "$HOME/.config/hyprcrop/work.toml" freeze
```

`-c <FILE>` and `--config <FILE>` work with every subcommand.

### Options

| Option | Description |
| --- | --- |
| `save_path` | Output directory. Defaults to `Screenshots` inside the XDG Pictures directory (or `~/Screenshots` if unset). |
| `filename_pattern` | `strftime` template for filenames (default: `hyprsnap_%Y%m%d_%H%M%S`; `.png` is appended automatically). |
| `toolbar_position` | Edge where the freeze toolbar appears: `top` (default), `bottom`, `left`, or `right`. |
| `capture_window_border` | Include the Hyprland window border in screencopy window captures (default: `false`). |
| `window_use_toplevel_export` | Capture window surfaces directly on Hyprland via toplevel export instead of screencopy (default: `false`). |
| `[freeze_glyphs]` | Toolbar button labels and font size. Replace with plain text if you do not use a Nerd Font. |
| `[freeze_buttons]` | Show or hide individual toolbar buttons. If all capture buttons are hidden, freeze mode defaults directly to drag-to-crop. |
| `[freeze_colors]` | CSS hex colors (`#RGB`, `#RGBA`, `#RRGGBB`, `#RRGGBBAA`) for the overlay, toolbar, buttons, and selection frames. |
| `[notifications]` | Notification toggle, message templates, timeout, and click action. |

### Notifications

Clicking the **Open** action on a capture notification runs `xdg-open` by
default. To use another viewer or editor, set `success_action` to a command such
as `"swayimg {path}"`; if `{path}` is omitted, HyprCrop appends the saved path
as the final argument. Set `success_timeout = 0` to send notifications without
an **Open** action, or `enabled = false` to disable notifications altogether.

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
label_text = "{{ colors.on_surface.default.hex }}"
hint_text = "{{ colors.on_surface.default.hex }}E6"

[freeze_colors.monitor_frame]
fill_idle = "{{ colors.primary_container.default.hex }}33"
fill_hovered = "{{ colors.primary.default.hex }}8C"
stroke_idle = "{{ colors.outline.default.hex }}"
stroke_hovered = "{{ colors.outline.default.hex }}"
label_text = "{{ colors.on_surface.default.hex }}"
hint_text = "{{ colors.on_surface.default.hex }}E6"
name_text_idle = "{{ colors.on_surface.default.hex }}80"

[freeze_colors.crop_frame]
stroke = "{{ colors.primary.default.hex }}"
label_text = "{{ colors.tertiary.default.hex }}"
```

</details>
