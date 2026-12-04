# Release notes

## Unreleased

- The `hyprcrop portal` command has been removed. Replace it with `hyprcrop freeze` in keybindings and scripts. In the freeze toolbar, choose **Window** or **Monitor**, then click the target.
- HyprCrop now captures through Wayland without requiring a desktop portal or PipeWire. The Linux build drops the Tokio, `ashpd`, and PipeWire crates.
- When updating the AUR source and binary packages to this release, remove `pipewire` and `xdg-desktop-portal-hyprland` from their runtime dependencies.
